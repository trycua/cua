//! [`Host`]: setup / status / stop / start / remove.

use crate::driver::{self, DriverSource};
use crate::helper_migration::{
    self, LegacyService, MigrationFacts, MigrationPlan, MigrationRecord, ServiceMigration,
    VerifyTiming,
};
use crate::preflight::{self, SessionProbe};
use crate::relay::{AccountTokens, ConnectedClient, MachinePatch, RegisterRequest, RelayClient};
use crate::service::{self, RunnerKind, ServiceManager, ServiceSpec, ServiceState};
use crate::{Error, Result};
use cua_home::channel::{CUA_CHANNEL_VAR, CuaChannel};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Where a host setup stopped (see [`Host::setup_staged`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupStage {
    /// Checking the request and this machine (GUI session, address).
    Preflight,
    /// Getting the account's token (relay mode).
    Token,
    /// Registering with the relay.
    Register,
    /// Getting cua-spacesd (download or local copy).
    Download,
    /// Installing and starting the host service.
    Service,
}

impl SetupStage {
    /// The stage as usage data and logs spell it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preflight => "preflight",
            Self::Token => "token",
            Self::Register => "register",
            Self::Download => "download",
            Self::Service => "service",
        }
    }
}

/// How clients reach this machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostMode {
    /// Join a cua-relay (outbound WSS; the default is
    /// [`crate::DEFAULT_RELAY_URL`]).
    Relay {
        /// Relay base URL.
        url: String,
    },
    /// Serve on `listen` with a generated env token.
    Direct {
        /// Listen address (`0.0.0.0:3211` for every interface).
        listen: SocketAddr,
    },
}

/// The file under `<home>/host` that keeps this computer's registrations
/// under other accounts than the signed-in one.
const REGISTRATIONS_FILE: &str = "registrations.json";

/// A relay registration of this computer under one account.
#[derive(Clone, Serialize, Deserialize)]
struct StoredRegistration {
    machine_id: String,
    machine_token: String,
}

impl std::fmt::Debug for StoredRegistration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredRegistration")
            .field("machine_id", &self.machine_id)
            .field("machine_token", &"<redacted>")
            .finish()
    }
}

/// Account id -> the registration of this computer under it, for accounts
/// that signed in here before and are not signed in now.
type Registrations = std::collections::BTreeMap<String, StoredRegistration>;

/// This account's saved registration of this computer in `kept`: keyed by
/// the account id the relay gave back, which is the token's subject on
/// every relay that takes `sub` as the account (the default), else found by
/// the token's verified email (the registration is also kept under it).
fn saved_registration(kept: &Registrations, token: &str) -> Option<StoredRegistration> {
    let by_sub = crate::device::token_subject(token).and_then(|sub| kept.get(&sub).cloned());
    by_sub.or_else(|| {
        crate::device::token_email(token).and_then(|email| kept.get(&email_key(&email)).cloned())
    })
}

/// The key a registration is also kept under, for the account's email.
fn email_key(email: &str) -> String {
    format!("email:{}", email.trim().to_lowercase())
}

/// Why this computer was not registered again under its saved id.
fn refused_saved_registration(id: &str, e: Error) -> Error {
    let reason = match &e {
        Error::PermissionDenied(_) => {
            "the computer is connected to the relay right now with another credential"
        }
        Error::Conflict(_) => "the id belongs to another account",
        _ => "the sign-in was refused",
    };
    let message = format!(
        "the relay did not accept this computer's saved registration ({}): {reason} ({e}). \
         It was not registered as a new computer, so no duplicate is listed; fix that and \
         try again, or remove the computer from your account first.",
        id.chars().take(8).collect::<String>(),
    );
    match e {
        Error::Unauthenticated(_) => Error::Unauthenticated(message),
        Error::Conflict(_) => Error::Conflict(message),
        _ => Error::PermissionDenied(message),
    }
}

/// The file under the machine-id directory (`<home>/spacesd`, which a
/// removal keeps) that remembers relay registrations of this computer whose
/// delete did not reach the relay.
const PENDING_REMOVALS_FILE: &str = "pending-removals.json";

/// The lock files (beside the machine id, so a removal of `<home>/host`
/// keeps them) of what several processes change: the app, its daemon and
/// the CLI.
const SETTINGS_LOCK: &str = "host-settings.lock";
const PENDING_REMOVALS_LOCK: &str = "pending-removals.lock";

/// The longest setup and a status wait for removals at a relay.
const REMOVALS_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// A removal the relay refuses or misses for this long is dropped.
const PENDING_REMOVAL_GIVE_UP_MS: u64 = 365 * 24 * 3600 * 1000;

/// A computer's registration on a relay that still has to be deleted.
#[derive(Clone, Serialize, Deserialize)]
pub struct PendingRemoval {
    /// The relay.
    pub relay_url: String,
    /// The computer's id on it.
    pub machine_id: String,
    /// What the relay last answered (or why it was not asked).
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    machine_token: String,
    #[serde(default)]
    since_ms: u64,
}

impl std::fmt::Debug for PendingRemoval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingRemoval")
            .field("relay_url", &self.relay_url)
            .field("machine_id", &self.machine_id)
            .field("last_error", &self.last_error)
            .finish_non_exhaustive()
    }
}

impl PendingRemoval {
    fn new(url: &str, id: &str, machine_token: String) -> Self {
        Self {
            relay_url: url.trim_end_matches('/').to_string(),
            machine_id: id.to_string(),
            last_error: None,
            machine_token,
            since_ms: now_ms(),
        }
    }

    fn same(&self, url: &str, id: &str) -> bool {
        self.machine_id == id && self.relay_url.trim_end_matches('/') == url.trim_end_matches('/')
    }

    /// Deletes it on the relay: with the computer's token, else (refused,
    /// or none) as the owner through `account`. Already gone counts.
    async fn try_delete(&self, account: Option<&RemovalAccount<'_>>) -> Result<()> {
        let relay = RelayClient::new(&self.relay_url)?;
        let mut refused = None;
        if !self.machine_token.is_empty() {
            match relay.delete(&self.machine_token, &self.machine_id).await {
                Ok(()) | Err(Error::NotFound(_)) => return Ok(()),
                Err(e @ (Error::Unauthenticated(_) | Error::PermissionDenied(_))) => {
                    refused = Some(e);
                }
                Err(e) => return Err(e),
            }
        }
        let Some(account) = account else {
            return Err(refused.unwrap_or_else(|| {
                Error::Unauthenticated("this computer has no token for the relay".into())
            }));
        };
        let token = account.tokens.access_token().await?;
        match relay
            .clone()
            .with_device_session(account.device_session.clone())
            .delete(&token, &self.machine_id)
            .await
        {
            Ok(()) | Err(Error::NotFound(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// The signed-in account a removal falls back to when the relay does not
/// take the computer's own token (or it has none).
pub struct RemovalAccount<'a> {
    /// The account's tokens.
    pub tokens: &'a dyn AccountTokens,
    /// This device's relay session, on a relay that requires an enrolled
    /// device.
    pub device_session: Option<String>,
}

/// Options for [`Host::setup`].
#[derive(Clone)]
pub struct SetupOptions {
    /// Relay or direct.
    pub mode: HostMode,
    /// Display name for this computer (default: this computer's name, or its
    /// current name when already set up). Changing an existing host's display
    /// name requires `allow_rename` to be true.
    pub name: Option<String>,
    /// Allow `name` to rename this computer when it is already set up with a
    /// different display name (`cua host setup --rename`). Default off, so
    /// running setup on the wrong computer with another host's name fails
    /// instead of renaming it.
    pub allow_rename: bool,
    /// Accounts (ids or emails) allowed besides the owner (relay mode).
    pub allow: Vec<String>,
    /// The driver binary; else `CUA_SPACESD_BIN`, a bundled one, or the
    /// release download.
    pub driver_bin: Option<PathBuf>,
    /// How to run it.
    pub runner: RunnerKind,
    /// Expose this machine's own desktop as a Space (default on; see
    /// [`crate::HostProfile`]).
    pub share_desktop: bool,
    /// Accept Space create, list and delete requests and run them on this
    /// machine's runtimes: from the owner's enrolled devices in relay mode,
    /// from the env token holder in direct mode. `None` (the default) is
    /// [`default_provide_spaces`]: on for a new relay setup, off for a new
    /// direct one, and what the machine already has when it was set up
    /// before (an earlier choice, or an earlier version's default, is never
    /// changed by setting up again).
    pub provide_spaces: Option<bool>,
    /// Provided Spaces at once (0: no limit). `None` for this and the limits
    /// below: what the machine already has when it was set up before, else
    /// [`crate::provided::DEFAULT_MAX_SPACES`] and no other limit.
    pub max_spaces: Option<u32>,
    /// Memory the provided Spaces may use in total, in GB (0: no limit).
    pub max_memory_gb: Option<u32>,
    /// Disk the provided Spaces may use in total, in GB (0: no limit).
    pub max_disk_gb: Option<u32>,
    /// How long a provided Space may run, in minutes (0: no limit).
    pub max_run_minutes: Option<u32>,
    /// The `cua` CLI the driver starts the host's cua daemon with when it
    /// is not running (default: this executable when it is `cua`, else
    /// `CUA_BIN`, else `cua` on `PATH`).
    pub cua_bin: Option<PathBuf>,
    /// Direct mode with Spaces: accept host calls (and connections to the
    /// Spaces this machine forwards) from any address, not only loopback,
    /// Tailscale and private LAN addresses, and allow a public listen
    /// address (see [`crate::direct`]). Default off.
    pub allow_any_address: bool,
    /// Direct mode: also join this relay in static-token mode (a
    /// self-hosted `cua-relay --tokens ...`), so callers that cannot reach
    /// the direct address reach this machine at `<relay>/m/<machine id>`
    /// with its env token. No account is involved.
    pub static_relay: Option<StaticRelay>,
    /// Direct mode on your own tailnet (Tailscale or Headscale): callers
    /// are identified by their tailnet login (the owner is this machine's
    /// tailnet user; `allow` names other tailnet users), so they need no
    /// env token. See [`crate::direct::tailnet_login`].
    pub tailnet: bool,
    /// Install the driver before registering (a single-use pairing code is
    /// then spent only once the download worked). Default off.
    pub download_first: bool,
    /// The machine exists only for Cua work (a cloud instance made for it,
    /// such as a `cua cloud add aws` host): it offers its own Space to jobs
    /// (`kind = "machine"`), where they run with its GPU and drivers as
    /// they are. Never for a computer you also use; default off.
    pub dedicated: bool,
    /// This device's relay session, when it is enrolled for the account
    /// (relay mode). Registering with it is the proof the relay vouches
    /// for ("an enrolled device's signature"), so the Mac the user just
    /// signed in on is not listed as a new, unconfirmed computer. `None`
    /// (not enrolled, or a pairing code) leaves the relay to flag it.
    pub device_session: Option<String>,
}

impl std::fmt::Debug for SetupOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SetupOptions")
            .field("mode", &self.mode)
            .field("name", &self.name)
            .field("allow_rename", &self.allow_rename)
            .field("allow", &self.allow)
            .field("driver_bin", &self.driver_bin)
            .field("runner", &self.runner)
            .field("share_desktop", &self.share_desktop)
            .field("provide_spaces", &self.provide_spaces)
            .field("max_spaces", &self.max_spaces)
            .field("max_memory_gb", &self.max_memory_gb)
            .field("max_disk_gb", &self.max_disk_gb)
            .field("max_run_minutes", &self.max_run_minutes)
            .field("cua_bin", &self.cua_bin)
            .field("allow_any_address", &self.allow_any_address)
            .field("static_relay", &self.static_relay)
            .field("tailnet", &self.tailnet)
            .field("download_first", &self.download_first)
            .field("dedicated", &self.dedicated)
            .field(
                "device_session",
                &self.device_session.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// A relay in static-token mode ([`SetupOptions::static_relay`]).
#[derive(Clone, PartialEq, Eq)]
pub struct StaticRelay {
    /// Relay base URL.
    pub url: String,
    /// One of its machine-registration tokens.
    pub token: String,
}

impl std::fmt::Debug for StaticRelay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaticRelay")
            .field("url", &self.url)
            .field("token", &"<redacted>")
            .finish()
    }
}

impl SetupOptions {
    /// Relay mode at `url` with defaults.
    pub fn relay(url: impl Into<String>) -> Self {
        Self {
            mode: HostMode::Relay { url: url.into() },
            name: None,
            allow_rename: false,
            allow: vec![],
            driver_bin: None,
            runner: RunnerKind::Auto,
            share_desktop: true,
            provide_spaces: None,
            max_spaces: None,
            max_memory_gb: None,
            max_disk_gb: None,
            max_run_minutes: None,
            cua_bin: None,
            allow_any_address: false,
            static_relay: None,
            tailnet: false,
            download_first: false,
            dedicated: false,
            device_session: None,
        }
    }

    /// Applies a profile's two settings.
    pub fn profile(mut self, profile: crate::HostProfile) -> Self {
        (self.share_desktop, self.provide_spaces) = profile.settings();
        self
    }

    /// Direct mode on `listen` with defaults.
    pub fn direct(listen: SocketAddr) -> Self {
        Self {
            mode: HostMode::Direct { listen },
            name: None,
            allow_rename: false,
            allow: vec![],
            driver_bin: None,
            runner: RunnerKind::Auto,
            share_desktop: true,
            provide_spaces: None,
            max_spaces: None,
            max_memory_gb: None,
            max_disk_gb: None,
            max_run_minutes: None,
            cua_bin: None,
            allow_any_address: false,
            static_relay: None,
            tailnet: false,
            download_first: false,
            dedicated: false,
            device_session: None,
        }
    }
}

/// Whether a setup that does not say provides Spaces
/// ([`SetupOptions::provide_spaces`] `None`): a machine set up before keeps
/// what it has (`existing`: its `config.json`, else its `host.json`, as
/// read; one that could not be read counts as off), so neither an earlier
/// choice nor an earlier version's default (off) ever flips. A new setup
/// provides Spaces in relay mode, where the owner's devices reach it, and
/// not in direct mode, where it is a plaintext listener to opt into.
pub fn default_provide_spaces(mode: &HostMode, existing: Option<Result<bool>>) -> bool {
    match existing {
        Some(Ok(provide)) => provide,
        Some(Err(_)) => false,
        None => matches!(mode, HostMode::Relay { .. }),
    }
}

/// `<home>/host/host.json`: the policy `cua-spacesd join --host-policy`
/// enforces on relay-asserted identities (reloaded when it changes).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostPolicy {
    /// Owner account id.
    pub owner: String,
    /// Owner email.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_email: Option<String>,
    /// Allowed account ids / emails besides the owner.
    #[serde(default)]
    pub allow: Vec<String>,
    /// Account ids / emails that may only watch (presence and a view-only
    /// stream); an entry here wins over `allow`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub viewers: Vec<String>,
    /// Also accept accounts the relay says the machine is shared with.
    #[serde(default = "yes")]
    pub trust_relay_allowlist: bool,
    /// Accepting clients.
    #[serde(default = "yes")]
    pub sharing: bool,
    /// This machine's own desktop is a Space. Off: relayed callers reach
    /// only `HostSpacesService` and the capabilities probe, and the driver
    /// runs without its desktop services.
    #[serde(default = "yes")]
    pub share_desktop: bool,
    /// Accept Space create, list and delete requests (`HostSpacesService`).
    #[serde(default)]
    pub provide_spaces: bool,
    /// Provided Spaces at once (0: no limit).
    #[serde(default = "default_max_spaces")]
    pub max_spaces: u32,
    /// macOS VMs at once on this Mac (at most two, Apple's license).
    #[serde(default = "default_max_macos")]
    pub max_macos_vms: u32,
    /// Memory the provided Spaces may use in total, in GB (0: no limit).
    #[serde(default)]
    pub max_memory_gb: u32,
    /// Disk the provided Spaces may use in total, in GB (0: no limit).
    #[serde(default)]
    pub max_disk_gb: u32,
    /// How long a provided Space may run, in minutes (0: no limit).
    #[serde(default)]
    pub max_run_minutes: u32,
    /// Where the driver reaches (and how it starts) this machine's cua
    /// daemon, which creates the provided Spaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spaces_daemon: Option<SpacesDaemon>,
    /// Direct mode: Spaces are provided without the relay, each reached at
    /// this machine's address on a forwarded port. `None` in relay mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct: Option<DirectHosting>,
    /// Identify tailnet callers by their tailnet login (`--tailnet`): the
    /// owner email and `allow` / `viewers` then name tailnet users.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tailnet_identity: bool,
    /// The machine exists only for Cua work (`--dedicated`, which `cua cloud add
    /// aws` hosts are set up with): jobs may run in its own Space
    /// (`kind = "machine"`). Off by default, and never on a computer you
    /// also use.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dedicated: bool,
    /// Forward `/share/...` requests to the cua daemon's share gateway
    /// (`cua share`): links to ports, files and folders the owner shares,
    /// reached through the relay. Off until the first `cua share` (or a
    /// relay-mode setup) turns it on; it takes effect on the next request.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shares: bool,
    /// The daemon's share gateway socket (`<cua home>/share/gateway.sock`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shares_gateway: Option<String>,
    /// Share edges in the owner's own cloud this computer joins, so public
    /// TCP shares of its Spaces reach players without Cua's relay
    /// (CUA-2602). Written by the cua daemon; read by cua-spacesd.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edges: Vec<ShareEdgeJoin>,
}

impl HostPolicy {
    /// This new policy with what setting up again does not change: the limits
    /// of the machine's `earlier` policy, unless `opts` names others, and its
    /// owner's share links and edges.
    fn keeping(mut self, earlier: Option<&HostPolicy>, opts: &SetupOptions) -> Self {
        if let Some(e) = earlier {
            self.max_spaces = e.max_spaces;
            self.max_macos_vms = e.max_macos_vms;
            self.max_memory_gb = e.max_memory_gb;
            self.max_disk_gb = e.max_disk_gb;
            self.max_run_minutes = e.max_run_minutes;
            if e.owner == self.owner {
                self.edges = e.edges.clone();
                if e.shares {
                    self.shares = true;
                    self.shares_gateway = self.shares_gateway.or(e.shares_gateway.clone());
                }
            }
        }
        for (limit, asked) in [
            (&mut self.max_spaces, opts.max_spaces),
            (&mut self.max_memory_gb, opts.max_memory_gb),
            (&mut self.max_disk_gb, opts.max_disk_gb),
            (&mut self.max_run_minutes, opts.max_run_minutes),
        ] {
            if let Some(asked) = asked {
                *limit = asked;
            }
        }
        self
    }
}

/// One share edge to join (see [`HostPolicy::edges`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareEdgeJoin {
    /// `wss://<edge host>`.
    pub url: String,
    /// The edge's token, in a file only the owner can read.
    pub token_file: PathBuf,
    /// This computer's id on the edge.
    pub machine_id: String,
}

/// How a host in direct mode provides Spaces (see [`crate::direct`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectHosting {
    /// The direct listener (`ip:port`); each Space's forwarded port is
    /// bound on the same IP.
    pub listen: String,
    /// Accept host calls and forwarded connections from any address, not
    /// only loopback, Tailscale and private LAN addresses.
    #[serde(default)]
    pub allow_any_address: bool,
}

/// How the host's driver reaches this machine's cua daemon.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpacesDaemon {
    /// The daemon's Unix socket (`<cua home>/cua.sock`).
    pub socket: String,
    /// The cua home the daemon runs with.
    pub cua_home: String,
    /// The `cua` CLI that starts it (`cua daemon start`) when the socket
    /// does not answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cua_bin: Option<String>,
}

impl HostPolicy {
    /// The Spaces settings this policy holds.
    pub fn spaces_settings(&self) -> crate::HostSpacesSettings {
        crate::HostSpacesSettings {
            share_desktop: self.share_desktop,
            provide_spaces: self.provide_spaces,
            max_spaces: self.max_spaces,
            max_macos_vms: self
                .max_macos_vms
                .min(crate::provided::MACOS_VM_LICENSE_LIMIT),
            max_memory_gb: self.max_memory_gb,
            max_disk_gb: self.max_disk_gb,
            max_run_minutes: self.max_run_minutes,
        }
    }
}

fn yes() -> bool {
    true
}

fn default_max_spaces() -> u32 {
    crate::provided::DEFAULT_MAX_SPACES
}

fn default_max_macos() -> u32 {
    crate::provided::MACOS_VM_LICENSE_LIMIT
}

/// The `cua` CLI to start the host's daemon with: `explicit`, else the
/// `cua` of the app bundle this process runs in (an app's daemon is its own
/// build), else this executable when it is `cua`, else `CUA_BIN`, else `cua`
/// on `PATH`.
fn find_cua_bin(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return Some(p.to_path_buf());
    }
    if let Some(p) = cua_home::bundled_cua() {
        return Some(p);
    }
    if let Ok(me) = std::env::current_exe()
        && me.file_stem().is_some_and(|s| s == "cua")
    {
        return Some(me);
    }
    if let Some(p) = std::env::var_os("CUA_BIN").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(p));
    }
    let exe = if cfg!(windows) { "cua.exe" } else { "cua" };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(exe))
        .find(|p| p.is_file())
}

/// `<home>/host/config.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostConfig {
    /// `relay` or `direct`.
    pub mode: String,
    /// Relay base URL (relay mode).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    /// Listen address (direct mode).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen: Option<String>,
    /// Display name.
    pub name: String,
    /// Machine id (relay mode, and direct mode with a static relay).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    /// Direct mode: the static-token relay this machine also joins
    /// ([`SetupOptions::static_relay`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub static_relay: Option<String>,
    /// Runner (`systemd`, `launchd`, `windows-task`, `process`).
    pub runner: String,
    /// Installed driver binary.
    pub driver_bin: PathBuf,
    /// Sharing (direct mode: the service runs).
    #[serde(default = "yes")]
    pub sharing: bool,
    /// This machine's desktop is a Space.
    #[serde(default = "yes")]
    pub share_desktop: bool,
    /// This machine provides Spaces (relay mode through the relay, direct
    /// mode on its direct address).
    #[serde(default)]
    pub provide_spaces: bool,
    /// Relay sharing is paused because nobody is signed in to the owner's
    /// account on this machine (see [`Host::pause_signed_out`]): the
    /// service is uninstalled so it neither runs nor starts at login, and
    /// the setup (machine token, policy, this file) stays so
    /// [`Host::resume_signed_in`] can bring it back.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paused_signed_out: bool,
    /// Sharing stopped because both settings were turned off (nothing to
    /// share): turning either on again shares again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stopped_for_nothing: bool,
    /// Direct mode on the owner's tailnet with tailnet identity
    /// (`--tailnet`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tailnet: bool,
    /// `CUA_MESH` as it was set where `cua host setup` ran (an explicit
    /// opt-in to the WireGuard®-based mesh, or out of it): passed on to the
    /// service. Unset, the service follows its own default (prefer).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mesh: Option<String>,
    /// `CUA_HOST_USD_PER_HOUR` as it was set where `cua host setup` ran:
    /// what this machine costs per hour (a cloud host's on-demand price),
    /// passed on to the service, which shows it to the pool. Unset: an owned
    /// machine ($0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usd_per_hour: Option<String>,
    /// The service's TCP port when it is not the channel's (3211, or 3221
    /// for Local): another program, most often another macOS user's host
    /// service, held the channel's port when setup ran (see
    /// [`crate::ports`]). Unset: the channel's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// The service's QUIC (UDP) port when it is not the channel's (3212, or
    /// 3222 for Local). Unset: the channel's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quic_port: Option<u16>,
    /// `CUA_CREDENTIAL_STORE` as it was set where `cua host setup` ran
    /// (`file` when the session was saved in `credentials.json`, as over
    /// SSH, where the login keychain cannot be used): passed on to the
    /// service, so it and the `cua daemon` it starts read the same session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_store: Option<String>,
    /// `CUA_HOME` as it was set where `cua host setup` ran: passed on to
    /// the service, so it and the `cua daemon` it starts use the same home.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cua_home: Option<String>,
}

impl HostConfig {
    /// Whether the service belongs on this machine. An installed service
    /// starts at every login, so it is uninstalled while the host is paused
    /// signed out, and while a direct host is stopped: there only the
    /// service being down keeps clients out (a stopped relay host stays
    /// online, and its policy and the relay refuse them).
    pub(crate) fn wants_service(&self) -> bool {
        !self.paused_signed_out && (self.mode == "relay" || self.sharing)
    }

    /// The ports the service listens on for a build of `channel`: the ones
    /// setup chose, else the channel's.
    pub fn service_ports(&self, channel: CuaChannel) -> cua_home::channel::Ports {
        let ports = channel.ports();
        cua_home::channel::Ports {
            tcp: self.port.unwrap_or(ports.tcp),
            quic: self.quic_port.unwrap_or(ports.quic),
            ..ports
        }
    }
}

/// `name` where setup runs, when set and not empty.
fn setup_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

/// `CUA_MESH` where setup runs, when set.
fn mesh_env() -> Option<String> {
    setup_env("CUA_MESH")
}

/// A macOS privacy pane the user must grant the driver in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionHint {
    /// `screen-recording` or `accessibility`.
    pub id: String,
    /// Human title.
    pub title: String,
    /// `x-apple.systempreferences:` URL of the pane (for the user to open).
    pub settings_url: String,
    /// What to do there.
    pub instructions: String,
}

/// The permission panes for `os` (`std::env::consts::OS` values). Only
/// macOS needs any. Never opened or granted by this crate.
pub fn permission_hints(os: &str, driver: &Path) -> Vec<PermissionHint> {
    if os != "macos" {
        return vec![];
    }
    let d = service_name(driver);
    // The app's executable runs the service: both are "Cua Spaces".
    let screen = d.clone();
    vec![
        PermissionHint {
            id: "screen-recording".into(),
            title: "Screen Recording".into(),
            settings_url:
                "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
                    .into(),
            instructions: format!(
                "System Settings → Privacy & Security → Screen & System Audio Recording: turn on {screen}, so people you share with can see this screen."
            ),
        },
        PermissionHint {
            id: "accessibility".into(),
            title: "Accessibility".into(),
            settings_url:
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
                    .into(),
            instructions: format!(
                "System Settings → Privacy & Security → Accessibility: turn on {d}, so they can control the mouse and keyboard."
            ),
        },
    ]
}

/// How System Settings lists the host service: "Cua Spaces" when the app
/// runs it, else "cua-spacesd (<path>)".
fn service_name(driver: &Path) -> String {
    if crate::service::is_app_helper_launcher(driver) {
        crate::service::app_helper_name().to_string()
    } else {
        format!("cua-spacesd ({})", driver.display())
    }
}

/// What a Mac that provides Spaces must allow in Local Network privacy, or
/// `None` (another OS, or no Spaces provided). Its macOS Spaces are Lume
/// VMs on vmnet (192.168.64.x), and the cua daemon that creates them must
/// reach the guest; macOS blocks that ("No route to host") until Local
/// Network access is allowed for the process responsible for the daemon.
/// For a host set up with the CLI, that is the cua-spacesd LaunchAgent
/// (`driver`), which starts the daemon when a Space is created, unless the
/// daemon was already running from Terminal or an SSH session: then it is
/// that app's (and over SSH nobody can be asked). macOS asks once, on this
/// Mac's own screen; it can't be granted from here. Linux Spaces (reached
/// through localhost) don't need it.
pub fn local_network_hint(os: &str, provide_spaces: bool, driver: &Path) -> Option<PermissionHint> {
    if os != "macos" || !provide_spaces {
        return None;
    }
    let d = service_name(driver);
    let short = if crate::service::is_app_helper_launcher(driver) {
        crate::service::app_helper_name()
    } else {
        "cua-spacesd"
    };
    Some(PermissionHint {
        id: "local-network".into(),
        title: "Local Network".into(),
        settings_url:
            "x-apple.systempreferences:com.apple.preference.security?Privacy_LocalNetwork".into(),
        instructions: format!(
            "macOS Spaces on this Mac need Local Network access for {d}. When \
             macOS asks \"Allow {short} to find devices on local networks?\" on this Mac's \
             screen, click Allow; or turn on {short} in System Settings → Privacy & \
             Security → Local Network. If the {cli} daemon was started from Terminal or over SSH, \
             run `{cli} daemon stop` so the host service starts it at the next create. If nobody sits \
             at this Mac (it is used over SSH), nothing can click Allow: run `sudo defaults write \
             com.apple.network.local-network AllowedEthernetLocalNetworkAddresses -array \
             192.168.64.0/24`, the same with `AllowedWiFiLocalNetworkAddresses`, then `sudo \
             shutdown -r now` (every app on this Mac can then reach its virtual computers). \
             Without it, macOS Space creates fail with \"No route to host\"; Linux Spaces don't \
             need it.",
            cli = crate::cli()
        ),
    })
}

/// The relay machine meta key saying whether this machine provides Spaces
/// (`on` / `off`), as of its last setup. Your other devices list a machine
/// that provides Spaces in their "Run on" menu even while it is offline
/// (with why), instead of leaving it out.
pub const META_PROVIDES_SPACES: &str = "cua.host.spaces";

/// The relay machine meta key with this machine's OS family (`macos`,
/// `linux`, `windows`), as of its last setup. The relay directory says
/// nothing else about the OS, so without it a client lists the machine
/// with no OS until it has connected to it.
pub const META_OS: &str = "cua.host.os";

/// The relay machine meta key with this machine's architecture (`arm64`,
/// `amd64`: the names Spaces use), as of its last setup.
pub const META_ARCH: &str = "cua.host.arch";

/// The relay machine meta key with the cloud a pool host runs in
/// (`hetzner`, `aws`...), from `CUA_HOST_CLOUD` where `cua host setup` ran
/// (the cloud-init of a machine the pool added sets it). Whichever machine
/// coordinates the pool places `--on <cloud>` work on it by this.
pub const META_CLOUD: &str = "cua.host.cloud";

/// The relay machine meta key saying this machine's Cua Spaces can answer the
/// phone app's requests (`1`): the Spaces it runs, their threads, a task. It
/// answers them only while the person has the phone app turned on
/// (`cua experiments enable mobile`); the key is the build's ability. A
/// machine without it is told to update, and its Spaces are not faked.
pub const META_PHONE_FEED: &str = "cua.host.phone";

/// `CUA_HOST_CLOUD`, when it names a cloud (lowercase letters and digits).
fn host_cloud() -> Option<String> {
    cloud_word(std::env::var("CUA_HOST_CLOUD").ok())
}

fn cloud_word(v: Option<String>) -> Option<String> {
    let v = v?.trim().to_ascii_lowercase();
    (!v.is_empty() && v.len() <= 32 && v.chars().all(|c| c.is_ascii_alphanumeric())).then_some(v)
}

/// This build's OS family, as Spaces name it.
fn os_family() -> &'static str {
    match std::env::consts::OS {
        "macos" => "macos",
        "windows" => "windows",
        "linux" => "linux",
        _ => "",
    }
}

/// This build's architecture, as Spaces name it.
fn arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        _ => "",
    }
}

/// The meta a host registers with, and keeps current on its relay row
/// (the daemon re-sends it whenever the setting changes and on every start,
/// so a row registered by an earlier version or before a setting changed
/// never goes stale: the phone and your other computers read it).
pub fn host_meta(provide_spaces: bool) -> std::collections::BTreeMap<String, String> {
    let mut meta = std::collections::BTreeMap::from([(
        META_PROVIDES_SPACES.to_string(),
        if provide_spaces { "on" } else { "off" }.to_string(),
    )]);
    meta.insert(META_PHONE_FEED.to_string(), "1".to_string());
    for (key, value) in [(META_OS, os_family()), (META_ARCH, arch())] {
        if !value.is_empty() {
            meta.insert(key.to_string(), value.to_string());
        }
    }
    if let Some(cloud) = host_cloud() {
        meta.insert(META_CLOUD.to_string(), cloud);
    }
    meta
}

/// What `status` reports (camelCase for the app).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostStatus {
    /// Set up (config present).
    pub configured: bool,
    /// `relay` or `direct`.
    pub mode: Option<String>,
    /// Relay base URL.
    pub relay_url: Option<String>,
    /// `http://<ip>:<port>` clients use in direct mode.
    pub direct_url: Option<String>,
    /// Where the direct-mode env token is (0600); never the token itself.
    pub env_token_path: Option<String>,
    /// Machine id (relay mode).
    pub machine_id: Option<String>,
    /// Display name.
    pub name: Option<String>,
    /// Accepting clients.
    pub sharing: bool,
    /// The service.
    pub service: ServiceState,
    /// How the runner keeps the service alive is not right yet, and the
    /// one command that fixes it (systemd: linger is off, so the service
    /// stops with the last login session). `None` when fine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_warning: Option<String>,
    /// Connected to the relay (relay mode, when the relay answered).
    pub online: Option<bool>,
    /// Who is connected (relay mode).
    pub clients: Vec<ConnectedClient>,
    /// Allowlist (relay mode).
    pub allow: Vec<String>,
    /// OS permission panes the user must grant (macOS).
    pub permissions: Vec<PermissionHint>,
    /// Last error talking to the relay, if any.
    pub error: Option<String>,
    /// The relay refused this computer's token: it was removed from the
    /// account (from another device, which detaches or deletes its Spaces).
    /// `host setup` then registers it again instead of calling it set up.
    #[serde(default)]
    pub revoked: bool,
    /// Who reached this machine recently, newest first (the driver's
    /// hash-chained access log).
    #[serde(default)]
    pub recent_access: Vec<crate::access::AccessRecord>,
    /// Set when the access log does not verify (edited or truncated).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_log_error: Option<String>,
    /// This machine's desktop is a Space (the default).
    #[serde(default = "yes")]
    pub share_desktop: bool,
    /// This machine provides Spaces to the owner's devices.
    #[serde(default)]
    pub provide_spaces: bool,
    /// Provided Spaces at once (0: no limit).
    #[serde(default)]
    pub max_spaces: u32,
    /// macOS VMs at once (at most two).
    #[serde(default)]
    pub max_macos_vms: u32,
    /// Memory the provided Spaces may use in total, in GB (0: no limit).
    #[serde(default)]
    pub max_memory_gb: u32,
    /// Disk the provided Spaces may use in total, in GB (0: no limit).
    #[serde(default)]
    pub max_disk_gb: u32,
    /// How long a provided Space may run, in minutes (0: no limit).
    #[serde(default)]
    pub max_run_minutes: u32,
    /// What the provided Spaces were given now, in GB (to show as "12 of 32
    /// GB").
    #[serde(default)]
    pub used_memory_gb: u32,
    #[serde(default)]
    pub used_disk_gb: u32,
    /// This machine's memory and disk in GB, to show next to the limits
    /// (0: not known).
    #[serde(default)]
    pub total_memory_gb: u32,
    #[serde(default)]
    pub total_disk_gb: u32,
    /// The Spaces this machine provides now (without their secrets).
    #[serde(default)]
    pub provided_spaces: Vec<crate::provided::ProvidedSpace>,
    /// Every remote create, delete and refusal, and settings changes,
    /// newest first.
    #[serde(default)]
    pub spaces_audit: Vec<crate::provided::SpacesAuditRecord>,
    /// Set when the Spaces audit does not verify.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spaces_audit_error: Option<String>,
    /// Relay sharing is paused until the owner signs in again
    /// ([`Host::pause_signed_out`]).
    #[serde(default)]
    pub paused_signed_out: bool,
    /// The account this machine is registered to (relay mode): its id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// The owner's email, when the relay gave one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_email: Option<String>,
    /// macOS: a Cua Spaces app that can run the host service is
    /// installed, so the host service can run as it.
    #[serde(default)]
    pub helper_available: bool,
    /// macOS: the old hand-written LaunchAgent
    /// (`com.trycua.spacesd.host`) is still there (loaded or its plist).
    #[serde(default)]
    pub legacy_service: bool,
}

/// Files under `<home>/host`.
#[derive(Clone, Debug)]
pub struct HostPaths {
    /// `<home>/host`.
    pub dir: PathBuf,
    /// `<home>/spacesd/id`.
    pub machine_id: PathBuf,
    /// `<home>/spacesd` (driver data dir).
    pub driver_data: PathBuf,
}

impl HostPaths {
    /// Paths for cua home `home` (`~/.cua`).
    pub fn new(home: &Path) -> Self {
        Self {
            dir: home.join("host"),
            machine_id: home.join("spacesd").join("id"),
            driver_data: home.join("spacesd"),
        }
    }
    /// `config.json`.
    pub fn config(&self) -> PathBuf {
        self.dir.join("config.json")
    }
    /// `host.json` (driver policy).
    pub fn policy(&self) -> PathBuf {
        self.dir.join("host.json")
    }
    /// `machine-token` (0600).
    pub fn machine_token(&self) -> PathBuf {
        self.dir.join("machine-token")
    }
    /// `env-token` (0600).
    pub fn env_token(&self) -> PathBuf {
        self.dir.join("env-token")
    }
    /// `relay-token` (0600): a static relay's registration token.
    pub fn relay_token(&self) -> PathBuf {
        self.dir.join("relay-token")
    }
    /// `relay-jwks.json`: the relay keys returned at registration.
    pub fn relay_jwks(&self) -> PathBuf {
        self.dir.join("relay-jwks.json")
    }
    /// The installed driver.
    pub fn driver_bin(&self) -> PathBuf {
        self.dir.join("bin").join(driver::binary_name())
    }
    /// `driver.log`.
    pub fn log(&self) -> PathBuf {
        self.dir.join("driver.log")
    }
    /// The driver's access log (`<driver data>/access.log`).
    pub fn access_log(&self) -> PathBuf {
        self.driver_data.join("access.log")
    }
}

pub(crate) fn write_secret(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // A fresh, exclusively created 0600 temp file (never an existing file or
    // symlink) renamed over the target, so the target is either the old or
    // the new content and is never readable by others.
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let mut last = None;
    for _ in 0..16 {
        let tmp = dir.join(format!(
            ".{name}.{}.{}.tmp",
            std::process::id(),
            random_hex(8)
        ));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut f = match opts.open(&tmp) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last = Some(e);
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        use std::io::Write as _;
        let written = f.write_all(content.as_bytes()).and_then(|()| f.sync_all());
        drop(f);
        if let Err(e) = written.and_then(|()| std::fs::rename(&tmp, path)) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        return Ok(());
    }
    Err(last
        .unwrap_or_else(|| std::io::Error::other("no free temp name"))
        .into())
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let text =
        serde_json::to_string_pretty(value).map_err(|e| Error::Internal(e.to_string()))? + "\n";
    write_secret(path, &text)
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match std::fs::read(path) {
        Ok(b) => serde_json::from_slice(&b)
            .map(Some)
            .map_err(|e| Error::Internal(format!("{}: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn read_secret(path: &Path) -> Result<String> {
    let s = std::fs::read_to_string(path)
        .map_err(|e| Error::NotFound(format!("{}: {e}", path.display())))?;
    Ok(s.trim().to_string())
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn random_hex(bytes: usize) -> String {
    let v: Vec<u8> = (0..bytes).map(|_| rand::random::<u8>()).collect();
    hex::encode(v)
}

/// Machine ids are `[a-z0-9-]{8,64}` (the relay's rule).
fn valid_machine_id(id: &str) -> bool {
    (8..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !id.starts_with('-')
        && !id.ends_with('-')
}

/// The environment variables of cua-spacesd's `--port` and `--quic-port`.
const PORT_ENV: &str = "CUA_ENV_PORT";
const QUIC_PORT_ENV: &str = "CUA_ENV_QUIC_PORT";
/// How long setup waits for this user's stopped service to let go of its
/// ports before it takes them to be another program's.
const PORT_RELEASE_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
/// The credential store setting (`file` or `keychain`) of `cua-auth`.
const CREDENTIAL_STORE_ENV: &str = "CUA_CREDENTIAL_STORE";

/// The environment variable with this machine's cost per hour (US
/// dollars), passed on to the host service.
pub const HOST_USD_PER_HOUR: &str = "CUA_HOST_USD_PER_HOUR";

/// [`HOST_USD_PER_HOUR`] where setup runs, when it is a non-negative
/// number.
fn host_usd_per_hour() -> Option<String> {
    let v = std::env::var(HOST_USD_PER_HOUR).ok()?;
    let v = v.trim();
    v.parse::<f64>()
        .ok()
        .filter(|p| p.is_finite() && *p >= 0.0)
        .map(|_| v.to_string())
}

/// The trimmed text of `path`; `None` when there is no such file, or what is
/// in it is not text. One that is there and can't be read (another user's,
/// a disk error) is an error, so that it is never replaced.
fn read_if_there(path: &Path) -> Result<Option<String>> {
    use std::io::ErrorKind;
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(Some(s.trim().to_string())),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidData) => Ok(None),
        Err(e) => {
            Err(std::io::Error::new(e.kind(), format!("can't read {}: {e}", path.display())).into())
        }
    }
}

/// Loads `path` or creates a random id there (same format as the driver).
fn load_or_create_machine_id(path: &Path) -> Result<String> {
    if let Some(id) = read_if_there(path)?
        && valid_machine_id(&id)
    {
        return Ok(id);
    }
    let id = random_hex(16);
    write_secret(path, &format!("{id}\n"))?;
    Ok(id)
}

/// This machine's host name.
pub(crate) fn hostname() -> String {
    for var in ["CUA_HOST_NAME", "COMPUTERNAME", "HOSTNAME"] {
        if let Ok(v) = std::env::var(var)
            && !v.trim().is_empty()
        {
            return v.trim().to_string();
        }
    }
    if let Ok(v) = std::fs::read_to_string("/etc/hostname")
        && !v.trim().is_empty()
    {
        return v.trim().to_string();
    }
    service::no_window(&mut std::process::Command::new("hostname"))
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "this computer".into())
}

/// The name a person knows this machine by, for display and as the default
/// relay machine / device name: `CUA_HOST_NAME` if set, then on macOS the
/// Sharing "Computer Name" ("cua's Mac Studio"), else the host name with a
/// trailing `.local` / `.localdomain` dropped ("Mac.localdomain" -> "Mac").
/// A name that is really a network address (a hosted Mac's Computer Name is
/// often its full host name, "mac-mini-01.example.com") keeps only its first
/// part ("mac-mini-01"): see [`person_name`].
pub(crate) fn friendly_name() -> String {
    if let Ok(v) = std::env::var("CUA_HOST_NAME")
        && !v.trim().is_empty()
    {
        return v.trim().to_string();
    }
    #[cfg(target_os = "macos")]
    if let Some(name) = std::process::Command::new("/usr/sbin/scutil")
        .args(["--get", "ComputerName"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return person_name(&name);
    }
    person_name(&hostname())
}

/// A computer name as a person reads it: a name with spaces or no dots
/// ("Ada's MacBook Pro", "studio") is kept as it is; a network host name
/// ("mac-mini-01.example.com", "Mac.localdomain") becomes its first part
/// ("mac-mini-01", "Mac"). An IP address is kept whole. The person can still
/// rename the computer afterwards.
pub(crate) fn person_name(raw: &str) -> String {
    let name = strip_local_suffix(raw);
    if name.chars().any(char::is_whitespace)
        || !name.contains('.')
        || name.parse::<std::net::IpAddr>().is_ok()
    {
        return name;
    }
    match name.split('.').next() {
        Some(first) if !first.is_empty() => first.to_string(),
        _ => name,
    }
}

/// Drops an mDNS / resolver suffix from a host name; keeps the name when
/// nothing would be left.
fn strip_local_suffix(host: &str) -> String {
    let host = host.trim();
    let lower = host.to_ascii_lowercase();
    for suffix in [".localdomain", ".local"] {
        if lower.ends_with(suffix) && host.len() > suffix.len() {
            return host[..host.len() - suffix.len()].to_string();
        }
    }
    host.to_string()
}

use crate::direct::lan_ip;

fn direct_url(listen: &str) -> Option<String> {
    let addr: SocketAddr = listen.parse().ok()?;
    let ip = if addr.ip().is_unspecified() {
        lan_ip().unwrap_or(addr.ip())
    } else {
        addr.ip()
    };
    Some(match ip {
        std::net::IpAddr::V6(v6) => format!("http://[{v6}]:{}", addr.port()),
        v4 => format!("http://{v4}:{}", addr.port()),
    })
}

fn user_home(cua_home: &Path) -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .or_else(|| cua_home.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// A change to this machine's Spaces settings ([`Host::configure`]);
/// `None` keeps the current value.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostSettingsChange {
    /// Share this desktop.
    pub share_desktop: Option<bool>,
    /// Provide Spaces.
    pub provide_spaces: Option<bool>,
    /// Provided Spaces at once (0: no limit).
    pub max_spaces: Option<u32>,
    /// macOS VMs at once (0 to 2).
    pub max_macos_vms: Option<u32>,
    /// Memory the provided Spaces may use in total, in GB (0: no limit).
    pub max_memory_gb: Option<u32>,
    /// Disk the provided Spaces may use in total, in GB (0: no limit).
    pub max_disk_gb: Option<u32>,
    /// How long a provided Space may run, in minutes (0: no limit).
    pub max_run_minutes: Option<u32>,
    /// The `cua` CLI that starts the daemon.
    pub cua_bin: Option<PathBuf>,
}

fn settings_detail(desktop: bool, provide: bool) -> String {
    format!(
        "share_desktop={} provide_spaces={}",
        if desktop { "on" } else { "off" },
        if provide { "on" } else { "off" }
    )
}

/// Host setup and control for one cua home.
pub struct Host {
    home: PathBuf,
    paths: HostPaths,
    manager: Option<Arc<dyn ServiceManager>>,
    preflight: Option<Arc<dyn SessionProbe>>,
    /// The Cua Spaces app with the helper (tests; else found).
    helper_app: Option<PathBuf>,
    /// The helper's runner (tests; else [`service::AppHelper`]).
    helper: Option<Arc<dyn ServiceManager>>,
    /// The old LaunchAgent (tests; else [`service::Launchd`]).
    legacy: Option<Arc<dyn LegacyService>>,
    verify: VerifyTiming,
    /// Optional `(start_wait, settle)` override for `confirm_running` (tests).
    confirm_timing: Option<(std::time::Duration, std::time::Duration)>,
    /// Whether setup waits for the relay to report this machine online
    /// (`None`: yes, except under the test runner).
    online_check: Option<bool>,
}

impl std::fmt::Debug for Host {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Host").field("home", &self.home).finish()
    }
}

impl Host {
    /// Host state under `home` (the cua home, `~/.cua`).
    pub fn new(home: impl Into<PathBuf>) -> Self {
        let home = home.into();
        Self {
            paths: HostPaths::new(&home),
            home,
            manager: None,
            preflight: None,
            helper_app: None,
            helper: None,
            legacy: None,
            verify: VerifyTiming::default(),
            confirm_timing: None,
            online_check: None,
        }
    }

    /// Whether setup waits until the relay reports this machine online
    /// before it reports success (on by default; tests with a fake runner
    /// turn it on to test it).
    pub fn with_online_check(mut self, on: bool) -> Self {
        self.online_check = Some(on);
        self
    }

    /// Uses `app` as the installed Cua Spaces app with its helper, run by
    /// `helper`, and `legacy` as the old LaunchAgent (tests).
    pub fn with_app_helper(
        mut self,
        app: PathBuf,
        helper: Arc<dyn ServiceManager>,
        legacy: Arc<dyn LegacyService>,
    ) -> Self {
        self.helper_app = Some(app);
        self.helper = Some(helper);
        self.legacy = Some(legacy);
        self
    }

    /// How long a moved host service has to prove itself (tests).
    pub fn with_verify_timing(mut self, timing: VerifyTiming) -> Self {
        self.verify = timing;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_confirm_timing(
        mut self,
        start_wait: std::time::Duration,
        settle: std::time::Duration,
    ) -> Self {
        self.confirm_timing = Some((start_wait, settle));
        self
    }

    /// The installed Cua Spaces app with its helper.
    fn helper_app(&self) -> Option<PathBuf> {
        if self.helper.is_some() {
            return self.helper_app.clone();
        }
        service::find_app_helper()
    }

    /// The helper's runner for `app`.
    fn helper_manager(&self, app: &Path) -> Arc<dyn ServiceManager> {
        match &self.helper {
            Some(h) => h.clone(),
            None => Arc::new(service::AppHelper::for_current_user(
                app.to_path_buf(),
                &user_home(&self.home),
            )),
        }
    }

    /// The old LaunchAgent.
    fn legacy(&self) -> Arc<dyn LegacyService> {
        match &self.legacy {
            Some(l) => l.clone(),
            None => Arc::new(service::Launchd::for_current_user(
                &user_home(&self.home),
                self.service_names(),
            )),
        }
    }

    /// Uses `manager` instead of the OS runner (tests, embedding).
    pub fn with_service_manager(mut self, manager: Arc<dyn ServiceManager>) -> Self {
        self.manager = Some(manager);
        self
    }

    /// Uses `probe` instead of the real macOS preflight checks (tests).
    pub fn with_preflight_probe(mut self, probe: Arc<dyn SessionProbe>) -> Self {
        self.preflight = Some(probe);
        self
    }

    /// The preflight probe: `with_preflight_probe`'s, else the real one.
    fn preflight_probe(&self) -> Arc<dyn SessionProbe> {
        self.preflight
            .clone()
            .unwrap_or_else(|| Arc::new(preflight::SystemProbe))
    }

    /// File locations.
    pub fn paths(&self) -> &HostPaths {
        &self.paths
    }

    /// The stored configuration, if set up.
    pub fn config(&self) -> Result<Option<HostConfig>> {
        read_json(&self.paths.config())
    }

    /// The stored driver policy (relay mode, and direct mode since direct
    /// hosting).
    pub fn policy(&self) -> Result<Option<HostPolicy>> {
        read_json(&self.paths.policy())
    }

    /// Holds the lock file `name` until the result is dropped (or this
    /// process dies). Never kept across an `.await`, nor taken twice.
    fn lock(&self, name: &str) -> Result<std::fs::File> {
        std::fs::create_dir_all(&self.paths.driver_data)?;
        let lock = cua_home::open_private(
            &self.paths.driver_data.join(name),
            std::fs::File::options().create(true).append(true),
        )?;
        lock.lock()?;
        Ok(lock)
    }

    /// Reads, changes with `f` and saves the policy as one step, so that the
    /// app, its daemon and the CLI never undo each other's change. Returns
    /// whether it changed; `None` when there is no policy.
    fn update_policy(&self, f: impl FnOnce(&mut HostPolicy)) -> Result<Option<bool>> {
        if !self.paths.policy().exists() {
            return Ok(None);
        }
        let _one = self.lock(SETTINGS_LOCK)?;
        let Some(before) = self.policy()? else {
            return Ok(None);
        };
        let mut policy = before.clone();
        f(&mut policy);
        let changed = policy != before;
        if changed {
            write_json(&self.paths.policy(), &policy)?;
        }
        Ok(Some(changed))
    }

    /// [`Self::update_policy`] for the configuration, which must be there.
    /// Returns it as saved.
    fn update_config(&self, f: impl FnOnce(&mut HostConfig)) -> Result<HostConfig> {
        self.require_config()?;
        let _one = self.lock(SETTINGS_LOCK)?;
        let mut config = self.require_config()?;
        f(&mut config);
        write_json(&self.paths.config(), &config)?;
        Ok(config)
    }

    fn manager(&self, runner: RunnerKind) -> Arc<dyn ServiceManager> {
        if runner == RunnerKind::AppHelper
            && let (Some(h), Some(_)) = (&self.helper, &self.helper_app)
        {
            return h.clone();
        }
        if let Some(m) = &self.manager {
            return m.clone();
        }
        Arc::from(service::manager_for(
            runner,
            &user_home(&self.home),
            &self.paths.dir,
            self.service_names(),
        ))
    }

    /// The names this home's host service is registered under (CUA-3512):
    /// from this home, never from environment variables, so the CLI and
    /// the app's daemon agree and a staging home never takes production's.
    pub fn service_names(&self) -> service::ServiceNames {
        service::ServiceNames::for_home(CuaChannel::current(), &self.home, &user_home(&self.home))
    }

    fn manager_for_config(&self, config: &HostConfig) -> Arc<dyn ServiceManager> {
        self.manager(RunnerKind::parse(&config.runner).unwrap_or(RunnerKind::Auto))
    }

    /// The command line the service runs.
    pub fn service_spec(&self, config: &HostConfig) -> ServiceSpec {
        self.service_spec_for(config, CuaChannel::current())
    }

    /// [`Host::service_spec`] for a build of `channel`: the ports it
    /// serves on are the channel's, so Cua Spaces Local's host runs beside
    /// the Stable one.
    pub(crate) fn service_spec_for(&self, config: &HostConfig, channel: CuaChannel) -> ServiceSpec {
        let p = &self.paths;
        let s = |p: PathBuf| p.to_string_lossy().into_owned();
        let mut args: Vec<String> = match config.mode.as_str() {
            "relay" => vec![
                "join".into(),
                "--relay".into(),
                config.relay_url.clone().unwrap_or_default(),
                "--relay-token-file".into(),
                s(p.machine_token()),
                "--host-policy".into(),
                s(p.policy()),
                "--machine-id-file".into(),
                s(p.machine_id.clone()),
            ]
            .into_iter()
            // The relay keys returned at registration: the driver refuses a
            // relay that presents any other assertion key.
            .chain(
                p.relay_jwks()
                    .is_file()
                    .then(|| ["--relay-jwks".to_string(), s(p.relay_jwks())])
                    .into_iter()
                    .flatten(),
            )
            .collect(),
            _ if config.static_relay.is_some() => {
                // Direct and through a static relay at once: the driver
                // serves its direct listener and joins the relay, with the
                // policy that makes it a host on both.
                vec![
                    "join".into(),
                    "--relay".into(),
                    config.static_relay.clone().unwrap_or_default(),
                    "--relay-token-file".into(),
                    s(p.relay_token()),
                    "--host-policy".into(),
                    s(p.policy()),
                    "--machine-id-file".into(),
                    s(p.machine_id.clone()),
                    "--listen".into(),
                    config.listen.clone().unwrap_or_default(),
                ]
            }
            _ => {
                let mut args: Vec<String> = vec![
                    "serve".into(),
                    "--listen".into(),
                    config.listen.clone().unwrap_or_default(),
                ];
                // Hosting Spaces directly: the driver serves
                // HostSpacesService on its listener from the policy. Only
                // then, so a direct desktop setup keeps working with a
                // driver that predates the flag.
                if config.provide_spaces && p.policy().is_file() {
                    args.extend(["--direct-host-policy".to_string(), s(p.policy())]);
                }
                // Your tailnet vouches for who calls (Tailscale or
                // Headscale `whois`), per the policy's owner and shares.
                if config.tailnet && p.policy().is_file() {
                    args.extend(["--tailnet-identity-policy".to_string(), s(p.policy())]);
                }
                args
            }
        };
        args.extend([
            "--token-file".into(),
            s(p.env_token()),
            "--data-dir".into(),
            s(p.driver_data.clone()),
        ]);
        // A machine that does not share its desktop serves remote callers
        // no desktop services, no Driver service and no /mcp at all:
        // providing Spaces never needs them (the policy refuses relayed
        // calls to the rest). The Cua Driver for this Mac's own coding
        // agents still runs: cua-spacesd starts it whatever these flags say,
        // and only "Let agents use apps on this Mac" turns it off.
        if !config.share_desktop {
            args.extend([
                "--no-desktop".into(),
                "--no-driver".into(),
                "--no-mcp".into(),
            ]);
        }
        let mut env = vec![("CUA_ENV_LOG".into(), "info".into())];
        // A Local build's host service is told its channel and ports, so it
        // runs beside a Stable one (3211 TCP, 3212 QUIC). Nothing is passed
        // for Stable: its service is the one it has always been, on
        // cua-spacesd's own defaults.
        //
        // The ports go twice. `--port` (the listener of a joined host;
        // `--listen` names a direct one) and `--quic-port` are on the
        // command line, where they show in `ps` and win; the environment
        // carries the same for everything the service starts, which reads
        // `CUA_ENV_PORT` and `CUA_CHANNEL`. The mesh media port is not
        // passed: it is 3212 for every channel, by design (a port of the
        // mesh's own network that guest Spaces and older cua-spacesd builds
        // fix, so two hosts on one Mac do not compete for it).
        //
        // The same goes for a pair setup chose because another program
        // (another macOS user's host service) held the channel's.
        let (ports, stable) = (config.service_ports(channel), CuaChannel::Stable.ports());
        if ports.tcp != stable.tcp {
            args.extend(["--port".to_string(), ports.tcp.to_string()]);
            env.push((PORT_ENV.into(), ports.tcp.to_string()));
        }
        if ports.quic != stable.quic {
            args.extend(["--quic-port".to_string(), ports.quic.to_string()]);
            env.push((QUIC_PORT_ENV.into(), ports.quic.to_string()));
        }
        if channel != CuaChannel::Stable {
            env.push((CUA_CHANNEL_VAR.into(), channel.name().into()));
        }
        if let Some(mesh) = &config.mesh {
            env.push(("CUA_MESH".into(), mesh.clone()));
        }
        if let Some(usd) = &config.usd_per_hour {
            env.push((HOST_USD_PER_HOUR.into(), usd.clone()));
        }
        // The session store and home setup used: without them the service
        // (and the `cua daemon` it starts) would look for the sign-in in
        // the default store, the keychain, which a session saved to the
        // file over SSH is not in.
        if let Some(store) = &config.credential_store {
            env.push((CREDENTIAL_STORE_ENV.into(), store.clone()));
        }
        if let Some(home) = &config.cua_home {
            env.push(("CUA_HOME".into(), home.clone()));
        }
        ServiceSpec {
            program: config.driver_bin.clone(),
            args,
            env,
            log_path: p.log(),
            working_dir: user_home(&self.home),
        }
    }

    /// Sets this machine up: installs the driver, registers with the relay
    /// (relay mode, as the account behind `tokens`) or generates an env
    /// token (direct mode), installs and starts the service. Re-running
    /// updates everything in place (and rotates the machine token).
    pub async fn setup(
        &self,
        opts: SetupOptions,
        tokens: &dyn AccountTokens,
    ) -> Result<HostStatus> {
        self.setup_staged(opts, tokens).await.map_err(|(_, e)| e)
    }

    /// [`Host::setup`], saying on failure which stage stopped it (usage
    /// data and the apps' messages tell "not signed in" from "the relay
    /// refused the account" from "the download failed").
    pub async fn setup_staged(
        &self,
        opts: SetupOptions,
        tokens: &dyn AccountTokens,
    ) -> std::result::Result<HostStatus, (SetupStage, Error)> {
        let mut stage = SetupStage::Preflight;
        self.setup_inner(opts, tokens, &mut stage)
            .await
            .map_err(|e| (stage, e))
    }

    /// [`Self::setup_steps`], undone when it fails on a machine that was
    /// not set up before: a setup that registered with the relay (and then
    /// wrote the machine token, the policy, the config or the service) and
    /// failed would otherwise leave a computer the relay lists, offline,
    /// while `host status` says it is not set up. The registration is
    /// deleted (or queued, when the relay cannot be told now, for
    /// [`Self::status`] and the next setup to retry) and the files it wrote
    /// go; the machine id stays, so the next setup registers the same
    /// computer again. A machine that was set up before keeps what it has:
    /// its configuration still describes it.
    async fn setup_inner(
        &self,
        opts: SetupOptions,
        tokens: &dyn AccountTokens,
        stage: &mut SetupStage,
    ) -> Result<HostStatus> {
        let fresh = matches!(self.config(), Ok(None));
        let device_session = opts.device_session.clone();
        let mut progress = SetupProgress::default();
        let result = self.setup_steps(opts, tokens, stage, &mut progress).await;
        // Only a setup that registered: one that stopped before leaves the
        // relay as it was, and files it did not write stay.
        if result.is_err() && fresh && progress.registered.is_some() {
            self.roll_back_setup(
                progress,
                &RemovalAccount {
                    tokens,
                    device_session,
                },
            )
            .await;
        }
        result
    }

    /// Undoes what a failed first setup did ([`Self::setup_inner`]).
    async fn roll_back_setup(&self, progress: SetupProgress, account: &RemovalAccount<'_>) {
        if let Some(runner) = progress.service
            && let Err(e) = self.manager(runner).uninstall()
        {
            tracing::warn!("could not remove the host service of the failed setup: {e}");
        }
        if let Some(mut reg) = progress.registered
            && let Err(e) = reg.try_delete(Some(account)).await
        {
            tracing::warn!(
                machine = %reg.machine_id,
                "could not take the failed setup off the relay; retried later: {e}"
            );
            reg.last_error = Some(e.to_string());
            if let Err(e) = self.add_pending_removals(&[reg]) {
                tracing::warn!("could not save the pending relay removal: {e}");
            }
        }
        for path in [
            self.paths.config(),
            self.paths.policy(),
            self.paths.machine_token(),
            self.paths.relay_jwks(),
        ] {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Refuses an explicit `requested` display name that differs from this
    /// computer's stored host name when `allow_rename` is false.
    ///
    /// Runs before sign-in, pairing-code redemption, driver download or
    /// service changes, so passing another host's `--name` on an already
    /// configured computer stops without modifying anything.
    pub fn check_rename(&self, requested: Option<&str>, allow_rename: bool) -> Result<()> {
        let existing = self.config()?;
        check_rename_against(existing.as_ref(), requested, allow_rename)
    }

    async fn setup_steps(
        &self,
        opts: SetupOptions,
        tokens: &dyn AccountTokens,
        stage: &mut SetupStage,
        progress: &mut SetupProgress,
    ) -> Result<HostStatus> {
        let existing = self.config()?;
        let requested_name = opts
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty());
        check_rename_against(existing.as_ref(), requested_name, opts.allow_rename)?;
        let runner = match (&self.manager, opts.runner) {
            (_, RunnerKind::Auto) if self.helper.is_some() => RunnerKind::AppHelper,
            (Some(m), _) => m.kind(),
            (None, r) => r.resolve(),
        };
        // The app's helper runs the cua-spacesd sealed in the app; its
        // launcher is the driver the config names (and the permission
        // checks ask).
        let helper_launcher = match runner {
            RunnerKind::AppHelper => Some(
                self.helper_app()
                    .map(|app| service::app_helper_launcher(&app))
                    .ok_or_else(|| {
                        Error::Service(format!(
                            "the host service runs inside the Cua Spaces app, which is not \
                             installed; install it, or run `{} host setup --runner launchd`",
                            crate::cli()
                        ))
                    })?,
            ),
            _ => None,
        };
        let name = requested_name
            .map(str::to_string)
            .or_else(|| {
                existing
                    .as_ref()
                    .map(|c| c.name.trim().to_string())
                    .filter(|n| !n.is_empty())
            })
            .unwrap_or_else(friendly_name);
        let provide_spaces = self.resolve_provide_spaces(&opts);
        if !opts.share_desktop && !provide_spaces {
            return Err(Error::InvalidArgument(
                "with neither the desktop nor Spaces there is nothing to share; use \
                 --share desktop, spaces or both"
                    .into(),
            ));
        }
        // Before anything else: without a GUI (Aqua) session, bootstrapping
        // the LaunchAgent would fail later, often with no useful message
        // (set up over ssh with nobody logged in at the console). Checked
        // first so a doomed setup never registers with the relay,
        // downloads the driver, or leaves a config file behind.
        if runner == RunnerKind::Launchd || runner == RunnerKind::AppHelper {
            preflight::check(
                self.preflight_probe().as_ref(),
                helper_launcher
                    .as_deref()
                    .unwrap_or(&self.paths.driver_bin()),
            )?;
        }
        // Hosting Spaces on the plaintext direct listener: never on a
        // public address without --allow-any-address.
        if let HostMode::Direct { listen } = &opts.mode
            && provide_spaces
            && let Some(warning) = crate::direct::check_listen(*listen, opts.allow_any_address)?
        {
            tracing::warn!("{warning}");
        }
        std::fs::create_dir_all(&self.paths.dir)?;
        // Every mode keeps a local env token (never sent to the relay).
        if read_if_there(&self.paths.env_token())?.is_none_or(|t| t.is_empty()) {
            write_secret(&self.paths.env_token(), &random_hex(24))?;
        }
        let mut config = HostConfig {
            name: name.clone(),
            runner: runner.as_str().into(),
            driver_bin: helper_launcher
                .clone()
                .unwrap_or_else(|| self.paths.driver_bin()),
            sharing: true,
            share_desktop: opts.share_desktop,
            provide_spaces,
            mesh: mesh_env(),
            usd_per_hour: host_usd_per_hour(),
            credential_store: setup_env(CREDENTIAL_STORE_ENV),
            cua_home: setup_env("CUA_HOME"),
            ..Default::default()
        };
        // A driver already on this machine (`--driver-bin`, CUA_SPACESD_BIN,
        // one beside the CLI) has its shared libraries checked before the
        // relay is asked: a binary that cannot start would register a
        // computer that never comes online. A downloaded one is checked
        // once it is installed (and a first setup it fails is rolled back).
        if helper_launcher.is_none()
            && let Ok(driver::DriverSource::Local(local)) =
                driver::locate(opts.driver_bin.as_deref())
        {
            check_libraries(&local)?;
        }
        let download_first = opts.download_first && helper_launcher.is_none();
        if download_first {
            *stage = SetupStage::Download;
            install_driver(opts.driver_bin.as_deref(), &config.driver_bin).await?;
            check_libraries(&config.driver_bin)?;
        }
        match &opts.mode {
            HostMode::Relay { url } => {
                let relay = RelayClient::new(url)?;
                let relay_with_device = relay
                    .clone()
                    .with_device_session(opts.device_session.clone());
                *stage = SetupStage::Token;
                let token = tokens.access_token().await?;
                *stage = SetupStage::Register;
                let id = load_or_create_machine_id(&self.paths.machine_id)?;
                // Re-running setup proves it is this machine with its current
                // machine token; the account session is used only for this
                // call and never stored under the host directory.
                // Another relay never sees it: with it, that relay could
                // act as this computer on the one it was made for.
                let left = self.registrations_left(existing.as_ref(), Some(relay.base()))?;
                let current = match &left {
                    Some(_) => None,
                    None => read_secret(&self.paths.machine_token()).ok(),
                };
                let reg = relay_with_device
                    .register_as_machine(
                        &token,
                        current.as_deref(),
                        &RegisterRequest {
                            id: id.clone(),
                            name: name.clone(),
                            allow: opts.allow.clone(),
                            host: None,
                            meta: host_meta(provide_spaces),
                        },
                    )
                    .await?;
                progress.registered = Some(PendingRemoval::new(
                    relay.base(),
                    &reg.machine.id,
                    reg.machine_token.clone(),
                ));
                if let Some(left) = left {
                    self.leave_relay(&left, |c| {
                        c.relay_url = Some(relay.base().to_string());
                        c.machine_id = Some(reg.machine.id.clone());
                    })?;
                }
                write_secret(&self.paths.machine_token(), &reg.machine_token)?;
                if reg.jwks.is_null() {
                    let _ = std::fs::remove_file(self.paths.relay_jwks());
                } else {
                    write_json(&self.paths.relay_jwks(), &reg.jwks)?;
                }
                self.replace_policy(
                    HostPolicy {
                        owner: reg.machine.owner.id.clone(),
                        owner_email: reg.machine.owner.email.clone(),
                        allow: opts.allow.clone(),
                        viewers: vec![],
                        trust_relay_allowlist: true,
                        sharing: true,
                        share_desktop: opts.share_desktop,
                        provide_spaces,
                        max_spaces: crate::provided::DEFAULT_MAX_SPACES,
                        max_macos_vms: crate::provided::MACOS_VM_LICENSE_LIMIT,
                        max_memory_gb: 0,
                        max_disk_gb: 0,
                        max_run_minutes: 0,
                        spaces_daemon: Some(self.spaces_daemon(opts.cua_bin.as_deref())),
                        direct: None,
                        tailnet_identity: false,
                        dedicated: opts.dedicated,
                        shares: true,
                        shares_gateway: Some(self.shares_gateway()),
                        edges: Vec::new(),
                    },
                    |p, earlier| p.keeping(earlier, &opts),
                )?;
                // Leftovers of earlier removals the relay missed go now (this
                // one is live and is never touched), so re-enabling cannot
                // leave a ghost behind. One that takes too long is retried
                // later ([`Self::status`]).
                let account = RemovalAccount {
                    tokens,
                    device_session: opts.device_session.clone(),
                };
                let live = Some((relay.base().to_string(), reg.machine.id.clone()));
                let _ = tokio::time::timeout(
                    REMOVALS_WAIT,
                    self.run_removals(Some((relay.base(), &account)), live),
                )
                .await;
                config.mode = "relay".into();
                config.relay_url = Some(relay.base().to_string());
                config.machine_id = Some(reg.machine.id);
            }
            HostMode::Direct { listen } => {
                config.mode = "direct".into();
                config.listen = Some(listen.to_string());
                if let Some(left) = self.registrations_left(existing.as_ref(), None)? {
                    self.leave_relay(&left, |c| {
                        c.mode = "direct".into();
                        c.listen = Some(listen.to_string());
                        c.relay_url = None;
                        c.machine_id = None;
                    })?;
                    let _ =
                        tokio::time::timeout(REMOVALS_WAIT, self.run_removals(None, None)).await;
                } else {
                    let _ = std::fs::remove_file(self.paths.machine_token());
                }
                // The env token holder is the owner: the policy the driver
                // serves HostSpacesService from, with the same limits as a
                // relay host (four Spaces, two macOS VMs per Mac).
                let mut policy = self.direct_policy(&listen.to_string(), opts.cua_bin.as_deref());
                if let Some(d) = policy.direct.as_mut() {
                    d.allow_any_address = opts.allow_any_address;
                }
                policy.share_desktop = opts.share_desktop;
                policy.provide_spaces = provide_spaces;
                policy.dedicated = opts.dedicated;
                config.tailnet = opts.tailnet;
                let tailnet_login = opts.tailnet.then(crate::direct::tailnet_login);
                self.replace_policy(policy, |p, earlier| {
                    let mut p = p.keeping(earlier, &opts);
                    if let Some(login) = tailnet_login {
                        // The tailnet's identity: this machine's tailnet user
                        // owns it, `--allow` names other tailnet users.
                        p.tailnet_identity = true;
                        p.owner_email = login;
                        p.allow = opts.allow.clone();
                    }
                    p
                })?;
                match &opts.static_relay {
                    Some(r) => {
                        write_secret(&self.paths.relay_token(), &r.token)?;
                        config.static_relay = Some(r.url.trim_end_matches('/').to_string());
                        config.machine_id =
                            Some(load_or_create_machine_id(&self.paths.machine_id)?);
                    }
                    None => {
                        let _ = std::fs::remove_file(self.paths.relay_token());
                    }
                }
            }
        }
        if !download_first && helper_launcher.is_none() {
            *stage = SetupStage::Download;
            install_driver(opts.driver_bin.as_deref(), &config.driver_bin).await?;
            check_libraries(&config.driver_bin)?;
        }
        *stage = SetupStage::Service;
        if runner == RunnerKind::AppHelper {
            // Never two services: the old LaunchAgent (and its binary)
            // goes before the helper starts.
            self.retire_legacy()?;
        }
        let manager = self.manager(runner);
        // This home's service under another home's names (a build before
        // CUA-3512): retired first, and only when it runs this home.
        let retired = manager.retire_legacy_names();
        let previous = self.config().ok().flatten();
        self.choose_ports(&mut config, previous.as_ref(), manager.as_ref())
            .await?;
        {
            let _one = self.lock(SETTINGS_LOCK)?;
            write_json(&self.paths.config(), &config)?;
        }
        manager.install(&self.service_spec(&config))?;
        progress.service = Some(runner);
        start_and_confirm(manager.as_ref(), &self.paths.log(), self.confirm_timing).await?;
        // "Added" means online for the user's other devices (CUA-3513): a
        // service that runs but never reaches the relay is not added.
        let online_check = self.online_check.unwrap_or(manager.state().kind != "fake");
        if online_check {
            self.confirm_online(&config, manager.as_ref()).await?;
        }
        self.restore_default_home(&retired);
        let _ = crate::provided::audit(
            &self.paths.dir,
            "config",
            "local",
            &config.name,
            &if opts.dedicated {
                format!(
                    "{} dedicated=on",
                    settings_detail(config.share_desktop, config.provide_spaces)
                )
            } else {
                settings_detail(config.share_desktop, config.provide_spaces)
            },
        );
        self.status().await
    }

    /// Saves `policy` in place of the one there, as `keep` makes it from what
    /// `cua host config` and the daemon set on this machine before (one that
    /// cannot be read is replaced by a new one).
    fn replace_policy(
        &self,
        policy: HostPolicy,
        keep: impl FnOnce(HostPolicy, Option<&HostPolicy>) -> HostPolicy,
    ) -> Result<()> {
        let _one = self.lock(SETTINGS_LOCK)?;
        let earlier = self.policy().ok().flatten();
        write_json(&self.paths.policy(), &keep(policy, earlier.as_ref()))
    }

    /// Everything of this computer listed on the relay of `existing` (its
    /// registration, and those under other accounts), when a setup moves it
    /// off that relay: to the relay `next`, or to direct mode (`None`).
    /// `None` when it stays, or was on no relay.
    fn registrations_left(
        &self,
        existing: Option<&HostConfig>,
        next: Option<&str>,
    ) -> Result<Option<Vec<PendingRemoval>>> {
        let Some((config, url)) = existing.and_then(|c| Some((c, c.relay_url.as_deref()?))) else {
            return Ok(None);
        };
        // The same relay may be written in another way (a trailing `/`).
        let same = |next: &str| RelayClient::new(url).is_ok_and(|r| r.base() == next);
        if next.is_some_and(same) {
            return Ok(None);
        }
        let own = config.machine_id.as_deref().map(|id| {
            let token = read_secret(&self.paths.machine_token()).unwrap_or_default();
            PendingRemoval::new(url, id, token)
        });
        let kept = self.registrations()?;
        let others = kept
            .values()
            .map(|r| PendingRemoval::new(url, &r.machine_id, r.machine_token.clone()));
        Ok(Some(own.into_iter().chain(others).collect()))
    }

    /// Moves this computer off the relay the registrations `left` are on:
    /// they wait to be deleted there with their own tokens, and nothing here
    /// uses those tokens any more. `to` puts what comes instead in the
    /// configuration, so a setup that fails later (and is run again) finds
    /// this done. In this order, a step that fails loses no token and lets
    /// none reach another relay.
    fn leave_relay(&self, left: &[PendingRemoval], to: impl FnOnce(&mut HostConfig)) -> Result<()> {
        self.add_pending_removals(left)?;
        for file in [
            self.paths.dir.join(REGISTRATIONS_FILE),
            self.paths.machine_token(),
        ] {
            match std::fs::remove_file(&file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        self.update_config(to)?;
        // Again: until the line above they were this computer's live
        // registration, which a status in another process takes off the list.
        self.add_pending_removals(left)
    }

    /// Sets `config`'s ports ([`HostConfig::port`], [`HostConfig::quic_port`]):
    /// the ones this service already has, else the channel's, while they
    /// are free; when another program holds them (most often another macOS
    /// user's host service on the same Mac), a per-user pair
    /// ([`crate::ports`]). This user's own service holding them is not
    /// another program: it is stopped (setup restarts it anyway) and its
    /// ports kept, so running setup again never moves them.
    ///
    /// A direct host listens where `--direct` says; only its QUIC port can
    /// move.
    async fn choose_ports(
        &self,
        config: &mut HostConfig,
        previous: Option<&HostConfig>,
        manager: &dyn ServiceManager,
    ) -> Result<()> {
        use crate::ports::{self, Transport};
        let channel = CuaChannel::current();
        let default = channel.ports();
        let listen = config
            .listen
            .as_deref()
            .and_then(|l| l.parse::<SocketAddr>().ok());
        // A joined host binds loopback; a direct one its listen address.
        let ip = listen.map_or(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), |l| {
            l.ip()
        });
        let fixed_tcp = listen.map(|l| l.port());
        let free = |(tcp, quic): ports::PortPair| {
            (fixed_tcp.is_some() || manager.port_free(SocketAddr::new(ip, tcp), Transport::Tcp))
                && manager.port_free(SocketAddr::new(ip, quic), Transport::Udp)
        };
        let mut preferred: Vec<ports::PortPair> = Vec::new();
        if let Some(p) = previous {
            let p = p.service_ports(channel);
            preferred.push((p.tcp, p.quic));
        }
        // The other environment's home (staging beside production) never
        // takes the channel's pair: production would find it taken the
        // next time it starts (CUA-3512).
        if self.service_names().other_env() {
            preferred.retain(|&pair| pair != (default.tcp, default.quic));
        } else {
            preferred.push((default.tcp, default.quic));
        }
        if !preferred.is_empty() && !free(preferred[0]) && manager.state().installed {
            // Perhaps this user's own service: stop it and give it a moment
            // to let go of its sockets.
            let _ = manager.stop();
            let deadline = tokio::time::Instant::now() + PORT_RELEASE_WAIT;
            while !free(preferred[0]) && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
        let candidates = ports::candidates(&preferred, ports::per_user_seed());
        // What the warning and the error name: this home's own pair, or
        // the first one it may take.
        let wanted = preferred.first().copied().unwrap_or(candidates[0]);
        let Some((tcp, quic)) = ports::first_free(&candidates, free) else {
            let (lo, hi) = ports::per_user_range();
            return Err(Error::Service(format!(
                "no free port for the host service: {}/{} (TCP/UDP) and the per-user ports \
                 {lo}-{hi} are all in use by other programs; stop one of them, then run \
                 `{} host setup` again",
                wanted.0,
                wanted.1,
                crate::cli()
            )));
        };
        let tcp = fixed_tcp.map_or(tcp, |_| default.tcp);
        if quic != wanted.1 || (fixed_tcp.is_none() && tcp != wanted.0) {
            tracing::warn!(
                "port {}/{} is in use by another program (another user's Cua host on this \
                 machine?); this host service listens on {tcp} (TCP) and {quic} (QUIC) instead",
                wanted.0,
                wanted.1,
            );
        }
        config.port = (tcp != default.tcp).then_some(tcp);
        config.quic_port = (quic != default.quic).then_some(quic);
        Ok(())
    }

    /// Whether a setup with `opts` provides Spaces: what it says, else
    /// [`default_provide_spaces`] for this machine (what it already has
    /// when it was set up before; on for a new relay setup).
    pub fn resolve_provide_spaces(&self, opts: &SetupOptions) -> bool {
        if let Some(p) = opts.provide_spaces {
            return p;
        }
        let existing = if self.paths.config().exists() {
            Some(
                self.config()
                    .and_then(|c| c.ok_or_else(|| Error::NotFound("config.json".into())))
                    .map(|c| c.provide_spaces),
            )
        } else if self.paths.policy().exists() {
            Some(
                self.policy()
                    .and_then(|p| p.ok_or_else(|| Error::NotFound("host.json".into())))
                    .map(|p| p.provide_spaces),
            )
        } else {
            None
        };
        default_provide_spaces(&opts.mode, existing)
    }

    /// The policy of a host in direct mode listening on `listen`: the env
    /// token holder (`local`) owns it; Spaces off until set.
    fn direct_policy(&self, listen: &str, cua_bin: Option<&Path>) -> HostPolicy {
        HostPolicy {
            owner: "local".into(),
            owner_email: None,
            allow: vec![],
            viewers: vec![],
            // No relay vouches for anyone in direct mode.
            trust_relay_allowlist: false,
            sharing: true,
            share_desktop: true,
            provide_spaces: false,
            max_spaces: crate::provided::DEFAULT_MAX_SPACES,
            max_macos_vms: crate::provided::MACOS_VM_LICENSE_LIMIT,
            max_memory_gb: 0,
            max_disk_gb: 0,
            max_run_minutes: 0,
            spaces_daemon: Some(self.spaces_daemon(cua_bin)),
            direct: Some(DirectHosting {
                listen: listen.to_string(),
                allow_any_address: false,
            }),
            tailnet_identity: false,
            dedicated: false,
            shares: false,
            shares_gateway: None,
            edges: Vec::new(),
        }
    }

    /// The command to run on a laptop to add this machine (direct mode
    /// only): `cua spaces add <address> --host --name <name> --token
    /// <token>` (`--host` when it provides Spaces).
    /// The address is the listen address, or for an every-interface bind
    /// this machine's Tailscale address, else its LAN address. Holds the
    /// env token: show it only to the owner.
    pub fn pairing_command(&self) -> Result<Option<String>> {
        let Some(config) = self.config()? else {
            return Ok(None);
        };
        if config.mode != "direct" {
            return Ok(None);
        }
        let Some(listen) = config
            .listen
            .as_deref()
            .and_then(|l| l.parse::<SocketAddr>().ok())
        else {
            return Ok(None);
        };
        let ip = if listen.ip().is_unspecified() {
            crate::direct::tailscale_ip()
                .or_else(lan_ip)
                .unwrap_or(listen.ip())
        } else {
            listen.ip()
        };
        if config.tailnet {
            // Tailnet identity: whoever the policy names adds it without a
            // token (their tailnet login is the credential).
            return Ok(Some(crate::direct::tailnet_pairing_command(
                &crate::direct::authority(ip, listen.port()),
                &config.name,
                config.provide_spaces,
            )));
        }
        let token = read_secret(&self.paths.env_token())?;
        Ok(Some(crate::direct::pairing_command(
            &crate::direct::authority(ip, listen.port()),
            &config.name,
            &token,
            config.provide_spaces,
        )))
    }

    /// How this machine's driver reaches its cua daemon (the one that
    /// creates provided Spaces): the daemon socket in this cua home, and
    /// the `cua` CLI that starts it.
    fn spaces_daemon(&self, cua_bin: Option<&Path>) -> SpacesDaemon {
        SpacesDaemon {
            socket: self.home.join("cua.sock").to_string_lossy().into_owned(),
            cua_home: self.home.to_string_lossy().into_owned(),
            cua_bin: find_cua_bin(cua_bin).map(|p| p.to_string_lossy().into_owned()),
        }
    }

    /// The socket of the cua daemon's share gateway in this cua home.
    pub fn shares_gateway(&self) -> String {
        self.home
            .join("share")
            .join("gateway.sock")
            .to_string_lossy()
            .into_owned()
    }

    /// Turns on forwarding of `/share/...` to the daemon's share gateway
    /// (`cua share`). The driver reads the policy on every request, so no
    /// restart is needed. Only a machine on the relay can share links: a
    /// machine that is not set up (or is in direct mode without a relay)
    /// gets an error that says how to join one. Returns whether the policy
    /// changed.
    pub fn enable_shares(&self) -> Result<bool> {
        let config = self.config()?.ok_or_else(|| {
            Error::NotFound(format!(
                "this machine is not on your cua.ai relay; set it up with `{} host setup`",
                crate::cli()
            ))
        })?;
        if config.mode != "relay" {
            return Err(Error::InvalidArgument(format!(
                "this machine is not on your cua.ai relay (direct mode); links need the relay: `{} host setup`",
                crate::cli()
            )));
        }
        self.update_policy(|p| {
            p.shares = true;
            p.shares_gateway = Some(self.shares_gateway());
        })?
        .ok_or_else(|| {
            Error::NotFound(format!(
                "this machine has no host policy; run `{} host setup`",
                crate::cli()
            ))
        })
    }

    /// Sets the share edges this computer joins (the cua daemon, for public
    /// TCP shares through the owner's own cloud). The edge token goes to a
    /// file only the owner can read; the policy holds its path. Returns
    /// whether the policy changed. A machine without a host policy has no
    /// cua-spacesd to join with, so this is a no-op there.
    pub fn set_share_edges(&self, edges: &[(String, String)]) -> Result<bool> {
        if self.policy()?.is_none() {
            return Ok(false);
        }
        let machine_id = load_or_create_machine_id(&self.paths.machine_id)?;
        let dir = self.paths.machine_id.with_file_name("edges");
        let mut want = Vec::new();
        for (url, token) in edges {
            let name: String = url
                .trim_start_matches("wss://")
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            let token_file = dir.join(format!("{name}.token"));
            write_secret(&token_file, &format!("{token}\n"))?;
            want.push(ShareEdgeJoin {
                url: url.clone(),
                token_file,
                machine_id: machine_id.clone(),
            });
        }
        let mut gone = Vec::new();
        let changed = self.update_policy(|p| {
            // An edge reaches Spaces only through the share gateway.
            if !want.is_empty() {
                p.shares = true;
                p.shares_gateway = Some(self.shares_gateway());
            }
            gone = std::mem::replace(&mut p.edges, want);
            gone.retain(|old| !p.edges.iter().any(|w| w.token_file == old.token_file));
        })?;
        for old in gone {
            let _ = std::fs::remove_file(&old.token_file);
        }
        Ok(changed.unwrap_or(false))
    }

    /// Changes this machine's Spaces settings (`cua host config`, the app's
    /// This machine settings). The driver's policy takes effect on the next
    /// relayed call; turning the desktop on or off also restarts the
    /// service, so a machine that does not share its desktop never runs its
    /// desktop services. Every change is a line in the Spaces audit.
    pub async fn configure(&self, change: HostSettingsChange) -> Result<HostStatus> {
        // One change at a time, from what is read here to what is saved.
        self.require_config()?;
        let one = self.lock(SETTINGS_LOCK)?;
        let mut config = self.require_config()?;
        let desktop = change.share_desktop.unwrap_or(config.share_desktop);
        let provide = change.provide_spaces.unwrap_or(config.provide_spaces);
        let relay = config.mode == "relay";
        // Both off is a valid choice: there is nothing to share, so sharing
        // stops (below) and the setup stays; turning one on again and
        // Resume sharing (`cua host start`) share again.
        let nothing = !desktop && !provide;
        if let Some(m) = change.max_macos_vms
            && m > crate::provided::MACOS_VM_LICENSE_LIMIT
        {
            return Err(Error::InvalidArgument(format!(
                "at most {} macOS VMs: {}",
                crate::provided::MACOS_VM_LICENSE_LIMIT,
                crate::provided::MACOS_LIMIT_REASON
            )));
        }
        // A direct host that starts providing Spaces needs a policy (one
        // set up before direct hosting existed has none).
        let policy = match self.policy()? {
            Some(p) => Some(p),
            None if !relay => config
                .listen
                .as_deref()
                .map(|l| self.direct_policy(l, change.cua_bin.as_deref())),
            None => None,
        };
        if !relay
            && provide
            && let Some(listen) = config
                .listen
                .as_deref()
                .and_then(|l| l.parse::<SocketAddr>().ok())
        {
            let any = policy
                .as_ref()
                .and_then(|p| p.direct.as_ref())
                .is_some_and(|d| d.allow_any_address);
            crate::direct::check_listen(listen, any)?;
        }
        // The driver's flags change with the desktop, and in direct mode
        // with Spaces (it serves HostSpacesService only then).
        let new_flags =
            desktop != config.share_desktop || (!relay && provide != config.provide_spaces);
        config.share_desktop = desktop;
        config.provide_spaces = provide;
        if let Some(mut p) = policy {
            p.share_desktop = desktop;
            p.provide_spaces = provide;
            if let Some(m) = change.max_spaces {
                p.max_spaces = m;
            }
            if let Some(m) = change.max_macos_vms {
                p.max_macos_vms = m;
            }
            if let Some(m) = change.max_memory_gb {
                p.max_memory_gb = m;
            }
            if let Some(m) = change.max_disk_gb {
                p.max_disk_gb = m;
            }
            if let Some(m) = change.max_run_minutes {
                p.max_run_minutes = m;
            }
            if p.spaces_daemon.is_none() || change.cua_bin.is_some() {
                p.spaces_daemon = Some(self.spaces_daemon(change.cua_bin.as_deref()));
            }
            write_json(&self.paths.policy(), &p)?;
        }
        write_json(&self.paths.config(), &config)?;
        drop(one);
        crate::provided::audit(
            &self.paths.dir,
            "config",
            "local",
            &config.name,
            &settings_detail(desktop, provide),
        )?;
        // Paused while signed out, or a stopped direct host: the service
        // stays uninstalled (a new plist would start it again at login);
        // resuming or starting installs it with these settings.
        let manager = self.manager_for_config(&config);
        // A service that should run but is down (a start that failed
        // before) starts again too, so trying the change again repairs it.
        let down = || config.sharing && !manager.state().running;
        if config.wants_service() && !nothing && (new_flags || down()) {
            manager.install(&self.service_spec(&config))?;
            if config.sharing {
                start_and_confirm(manager.as_ref(), &self.paths.log(), self.confirm_timing).await?;
            }
        }
        if nothing && config.sharing {
            // Stop advertising: the relay lists it as not sharing (other
            // devices say it shares neither its desktop nor Spaces).
            self.update_config(|c| c.stopped_for_nothing = true)?;
            return self.stop_sharing().await;
        }
        if !nothing && !config.sharing && config.stopped_for_nothing {
            // It stopped only because there was nothing to share: there is
            // again, so it shares again (a stop the owner asked for stays).
            self.update_config(|c| c.stopped_for_nothing = false)?;
            return self.start_sharing().await;
        }
        self.status().await
    }

    /// Current state: config, service, and (relay mode) the relay's view
    /// with the connected clients.
    pub async fn status(&self) -> Result<HostStatus> {
        self.retry_pending_removals().await;
        let Some(config) = self.config()? else {
            return Ok(HostStatus::default());
        };
        let policy = self.policy()?;
        let manager = self.manager_for_config(&config);
        let provided_now = crate::provided::load_provided(&self.paths.dir).unwrap_or_default();
        let mut status = HostStatus {
            configured: true,
            mode: Some(config.mode.clone()),
            relay_url: config.relay_url.clone(),
            direct_url: config.listen.as_deref().and_then(direct_url),
            env_token_path: Some(self.paths.env_token().to_string_lossy().into_owned()),
            machine_id: config.machine_id.clone(),
            name: Some(config.name.clone()),
            sharing: policy.as_ref().map_or(config.sharing, |p| p.sharing),
            share_desktop: config.share_desktop,
            provide_spaces: config.provide_spaces,
            max_spaces: policy.as_ref().map_or(0, |p| p.max_spaces),
            max_macos_vms: policy
                .as_ref()
                .map_or(0, |p| p.spaces_settings().max_macos_vms),
            max_memory_gb: policy.as_ref().map_or(0, |p| p.max_memory_gb),
            max_disk_gb: policy.as_ref().map_or(0, |p| p.max_disk_gb),
            max_run_minutes: policy.as_ref().map_or(0, |p| p.max_run_minutes),
            used_memory_gb: crate::provided::gb_up(crate::provided::used_memory_mb(&provided_now)),
            used_disk_gb: crate::provided::used_disk_gb(&provided_now).min(u64::from(u32::MAX))
                as u32,
            total_memory_gb: crate::sysinfo_gb::memory(),
            total_disk_gb: crate::sysinfo_gb::disk(&self.paths.dir),
            provided_spaces: crate::provided::load_provided(&self.paths.dir)
                .unwrap_or_default()
                .iter()
                .map(crate::provided::ProvidedSpace::public)
                .collect(),
            service: manager.state(),
            service_warning: manager.warning(),
            allow: policy.as_ref().map(|p| p.allow.clone()).unwrap_or_default(),
            permissions: self.missing_permissions(&config),
            ..Default::default()
        };
        if config.mode == "direct" {
            status.sharing = config.sharing && status.service.running;
        }
        if config.mode == "relay"
            && let Some(p) = policy.as_ref()
        {
            status.owner = Some(p.owner.clone()).filter(|o| !o.is_empty());
            status.owner_email = p.owner_email.clone();
        }
        status.paused_signed_out = config.paused_signed_out;
        if cfg!(target_os = "macos") || self.helper.is_some() {
            status.helper_available = self.helper_app().is_some();
            status.legacy_service = self.legacy().found().present();
        }
        if let (Some(url), Some(id)) = (&config.relay_url, &config.machine_id) {
            match recall_relay_view(url, id, self.relay_machine(url, id).await) {
                Ok(m) => {
                    status.online = Some(m.online);
                    // Paused: nobody can reach it, whatever the relay's
                    // sharing switch says.
                    status.sharing = m.sharing && !config.paused_signed_out;
                    status.clients = m.clients;
                    if !m.allow.is_empty() {
                        status.allow = m.allow;
                    }
                }
                Err(e) => {
                    status.revoked = matches!(e, Error::Unauthenticated(_));
                    status.error = Some(e.to_string());
                }
            }
        }
        self.add_access(&mut status, now_ms());
        let audit = crate::provided::read_audit(&self.paths.dir, crate::access::RECENT_LIMIT);
        status.spaces_audit = audit.recent;
        status.spaces_audit_error = audit.error;
        Ok(status)
    }

    /// The permissions left to grant: every one macOS needs, less the ones
    /// the driver reports granted (asked afresh on each status, so a grant
    /// shows without restarting anything). All of them when it cannot say.
    fn missing_permissions(&self, config: &HostConfig) -> Vec<PermissionHint> {
        // Screen Recording and Accessibility let people you share with see
        // and control this desktop. A machine that only provides Spaces
        // (a spare Mac) keeps its desktop private and runs Spaces in VMs,
        // so it needs neither.
        if !config.share_desktop {
            return vec![];
        }
        let hints = permission_hints(std::env::consts::OS, &config.driver_bin);
        if hints.is_empty() {
            return hints;
        }
        match self.preflight_probe().permission_status(&config.driver_bin) {
            Some((screen, ax)) => hints
                .into_iter()
                .filter(|h| match h.id.as_str() {
                    "screen-recording" => !screen,
                    "accessibility" => !ax,
                    _ => true,
                })
                .collect(),
            None => hints,
        }
    }

    /// Fills the recent accesses from the driver's log and adds the callers
    /// active right now to `clients`: every one in direct mode (there is no
    /// relay presence), and in relay mode the ones the relay cannot see
    /// (token and viewer callers) or all of them when the relay did not
    /// answer. Only connections count ([`crate::access::AccessKind`]): a
    /// relay client whose calls this machine logged as background probes,
    /// thumbnails or refusals only is not "connected now".
    fn add_access(&self, status: &mut HostStatus, now_ms: u64) {
        let report = crate::access::read(&self.paths.access_log(), crate::access::STATUS_LIMIT);
        status.clients.retain(|c| {
            crate::access::relay_client_connected(
                &report.recent,
                &c.id,
                c.since.saturating_mul(1000),
                now_ms,
            )
            .unwrap_or(true)
        });
        let relay_answered = status.online.is_some();
        let active: Vec<ConnectedClient> = crate::access::active(&report.recent, now_ms)
            .into_iter()
            .filter(|r| !(relay_answered && r.via == "relay"))
            .map(|r| ConnectedClient {
                id: format!("{}:{}", r.via, r.who),
                email: None,
                name: Some(r.who.clone()),
                streams: 0,
                since: r.at_ms / 1000,
            })
            .collect();
        status.clients.extend(active);
        status.recent_access = report.recent;
        status.access_log_error = report.error;
    }

    async fn relay_machine(&self, url: &str, id: &str) -> Result<crate::Machine> {
        let token = read_secret(&self.paths.machine_token())?;
        RelayClient::new(url)?.machine(&token, id).await
    }

    /// Takes `name` as this machine's display name when `machine_id` is
    /// this machine's relay registration (after the owner renamed it on
    /// the relay from an enrolled device). Returns whether it did: another
    /// machine, or a machine not set up, is left alone.
    pub fn adopt_name(&self, machine_id: &str, name: &str) -> Result<bool> {
        let Some(config) = self.config()? else {
            return Ok(false);
        };
        if config.machine_id.as_deref() != Some(machine_id) || name.trim().is_empty() {
            return Ok(false);
        }
        self.update_config(|c| c.name = name.trim().to_string())?;
        Ok(true)
    }

    fn require_config(&self) -> Result<HostConfig> {
        self.config()?.ok_or_else(|| {
            Error::NotFound(format!(
                "this computer is not set up for access (run `{} host setup`)",
                crate::cli()
            ))
        })
    }

    fn set_policy_sharing(&self, sharing: bool) -> Result<()> {
        self.update_policy(|p| p.sharing = sharing)?;
        Ok(())
    }

    /// "Stop sharing": relay mode cuts every client at the relay and refuses
    /// new ones (and the driver's policy refuses them too); direct mode
    /// stops the service and uninstalls it, so the next login does not
    /// start it again.
    pub async fn stop_sharing(&self) -> Result<HostStatus> {
        let config = self.require_config()?;
        match (config.relay_url.clone(), config.machine_id.clone()) {
            (Some(url), Some(id)) => {
                // The local policy first: even if the relay is unreachable the
                // driver refuses relayed clients from now on.
                self.set_policy_sharing(false)?;
                // And the owner's choice, which a later sign-in brings
                // sharing back from: a stop the relay missed is still a stop.
                self.update_config(|c| c.sharing = false)?;
                let token = read_secret(&self.paths.machine_token())?;
                RelayClient::new(&url)?.stop_sharing(&token, &id).await?;
            }
            _ => {
                // Stopped on its own first: uninstalling does not report a
                // service that would not stop. One that is already gone is
                // an error to stop (systemd, Windows).
                let manager = self.manager_for_config(&config);
                let state = manager.state();
                if state.installed || state.running {
                    manager.stop()?;
                }
                self.update_config(|c| c.sharing = false)?;
                manager.uninstall()?;
            }
        }
        self.status().await
    }

    /// Undoes [`Host::stop_sharing`]. Refused while neither the desktop
    /// nor Spaces is on: there is nothing to share.
    pub async fn start_sharing(&self) -> Result<HostStatus> {
        let mut config = self.require_config()?;
        if !config.share_desktop && !config.provide_spaces {
            return Err(Error::InvalidArgument(format!(
                "there is nothing to share: turn on the desktop or Spaces first \
                 (`{} host config --desktop on` or `--provide-spaces on`)",
                crate::cli()
            )));
        }
        match (&config.relay_url, &config.machine_id) {
            (Some(url), Some(id)) => {
                let was_sharing = config.sharing;
                let was_policy_sharing = self.policy()?.map(|p| p.sharing);
                let token = read_secret(&self.paths.machine_token())?;
                RelayClient::new(url)?.start_sharing(&token, id).await?;
                self.set_policy_sharing(true)?;
                // An explicit start (`cua host start`) ends a pause too.
                config.paused_signed_out = false;
                config.stopped_for_nothing = false;
                // The service stays up while sharing is stopped; one that
                // went down (a failed start) is started again here.
                let manager = self.manager_for_config(&config);
                if !manager.state().running {
                    let result = match manager.install(&self.service_spec(&config)) {
                        Ok(()) => {
                            start_and_confirm(
                                manager.as_ref(),
                                &self.paths.log(),
                                self.confirm_timing,
                            )
                            .await
                        }
                        Err(e) => Err(e),
                    };
                    if let Err(e) = result {
                        if was_policy_sharing == Some(false) {
                            let _ = self.set_policy_sharing(false);
                        }
                        if !was_sharing && let Ok(relay) = RelayClient::new(url) {
                            let _ = relay.stop_sharing(&token, id).await;
                        }
                        return Err(e);
                    }
                }
            }
            _ => {
                let manager = self.manager_for_config(&config);
                let result = match manager.install(&self.service_spec(&config)) {
                    Ok(()) => {
                        start_and_confirm(manager.as_ref(), &self.paths.log(), self.confirm_timing)
                            .await
                    }
                    Err(e) => Err(e),
                };
                if let Err(e) = result {
                    // Still stopped: nothing may start it at login.
                    if !config.sharing {
                        let _ = manager.uninstall();
                    }
                    return Err(e);
                }
            }
        }
        self.update_config(|c| {
            c.sharing = true;
            c.paused_signed_out = false;
            c.stopped_for_nothing = false;
        })?;
        self.status().await
    }

    /// Pauses relay sharing because nobody is signed in to the owner's
    /// account here (signed out, or a session that can no longer refresh):
    /// the driver's policy refuses relayed clients, and the service is
    /// stopped and uninstalled, so this machine leaves the relay (offline
    /// for the account) and does not join it again at login. The setup
    /// stays (machine token, policy, config) for
    /// [`Host::resume_signed_in`]. Direct mode, and a machine that is not
    /// set up, are left alone: they do not use the account.
    pub async fn pause_signed_out(&self) -> Result<HostStatus> {
        let Some(config) = self.config()? else {
            return self.status().await;
        };
        if config.mode != "relay" {
            return self.status().await;
        }
        // The flag first: a settings change racing this one never installs
        // the service again.
        self.update_config(|c| c.paused_signed_out = true)?;
        // Even if something starts the driver anyway, it refuses relayed
        // clients. `config.sharing` keeps the owner's own choice.
        self.set_policy_sharing(false)?;
        self.manager_for_config(&config).uninstall()?;
        let _ = crate::provided::audit(
            &self.paths.dir,
            "config",
            "local",
            &config.name,
            "relay sharing paused: signed out",
        );
        self.status().await
    }

    /// Undoes [`Host::pause_signed_out`] once the owner is signed in again:
    /// `account` is the signed-in account's id (or email). Another account
    /// is refused: it cannot use this registration, and sharing the old
    /// account's machine under it would be wrong
    /// ([`Host::resume_or_switch_account`] registers it again for that
    /// account instead). Sharing comes back as the owner
    /// left it (stopped stays stopped, but online).
    pub async fn resume_signed_in(&self, account: &str) -> Result<HostStatus> {
        let config = self.require_config()?;
        if !config.paused_signed_out {
            return self.status().await;
        }
        if let Some(p) = self.policy()?
            && !owned_by(&p, account)
        {
            return Err(Error::InvalidArgument(
                "this computer was set up for another Cua account; sign in to that \
                 account, or register this computer again for this one"
                    .into(),
            ));
        }
        self.set_policy_sharing(config.sharing)?;
        // Stopped stays stopped, but online: a registration made while the
        // owner had stopped sharing starts as sharing on the relay, so the
        // stop is sent again (it changes nothing when the relay has it).
        if !config.sharing
            && let (Some(url), Some(id)) = (&config.relay_url, &config.machine_id)
            && let Ok(token) = read_secret(&self.paths.machine_token())
        {
            RelayClient::new(url)?.stop_sharing(&token, id).await?;
        }
        let manager = self.manager_for_config(&config);
        let started = match manager.install(&self.service_spec(&config)) {
            Ok(()) => {
                start_and_confirm(manager.as_ref(), &self.paths.log(), self.confirm_timing).await
            }
            Err(e) => Err(e),
        };
        if let Err(e) = started {
            // Still paused (and refusing clients), so the next sign-in
            // check tries again instead of finding a sharing host that is
            // not running.
            self.set_policy_sharing(false)?;
            return Err(e);
        }
        self.update_config(|c| c.paused_signed_out = false)?;
        let _ = crate::provided::audit(
            &self.paths.dir,
            "config",
            "local",
            &config.name,
            "relay sharing resumed: signed in",
        );
        self.status().await
    }

    /// [`Host::resume_signed_in`] that also follows a switch of account:
    /// when `account` is not the machine's owner, this computer is
    /// registered again for the signed-in account (behind `tokens`), so
    /// signing in as someone else needs no manual remove and set up. The
    /// relay still decides: it only accepts the registration of the account
    /// that signed in. Direct mode is left alone.
    pub async fn resume_or_switch_account(
        &self,
        account: &str,
        tokens: &dyn AccountTokens,
    ) -> Result<HostStatus> {
        let config = self.require_config()?;
        if config.mode == "relay"
            && let Some(p) = self.policy()?
            && !owned_by(&p, account)
        {
            return self.switch_account(tokens).await;
        }
        self.resume_signed_in(account).await
    }

    /// `cua host setup --pair` on a computer whose relay sharing is paused
    /// because it was set up for another account: the pairing code stands
    /// in for the account it was made in, and this computer is registered
    /// again for that account the way a sign-in as it would
    /// ([`Host::resume_or_switch_account`]), with no remove and set up.
    /// The relay registers the computer to the account that made the code
    /// (and refuses a code that is used, expired or revoked). `None` when
    /// this computer is not paused like that: a plain setup applies.
    pub async fn rejoin_with_code(
        &self,
        code: &crate::pairing::PairingCodeToken,
    ) -> Result<Option<HostStatus>> {
        match self.config()? {
            Some(c) if c.mode == "relay" && c.paused_signed_out && self.policy()?.is_some() => {
                self.switch_account(code).await.map(Some)
            }
            _ => Ok(None),
        }
    }

    /// Registers this computer again for the account behind `tokens`, which
    /// is not the one it was set up for. The old registration belongs to
    /// the previous account (the relay refuses its id, and the machine's
    /// mesh key was bound to it), so this computer registers under a machine
    /// id of the new account and takes a new mesh key; its name, what it
    /// shares and the Provide Spaces setting stay. The previous account's
    /// allowlist is not carried over. While it still runs Spaces for the
    /// previous account it stays paused instead (they are not handed to
    /// another account). The registration it leaves is kept
    /// (see [`Registrations`]) for when that account signs in again, so
    /// switching back reuses it: no machines pile up on the relay, and what
    /// is tied to the machine (its provided Spaces) stays with it.
    async fn switch_account(&self, tokens: &dyn AccountTokens) -> Result<HostStatus> {
        let mut config = self.require_config()?;
        if config.relay_url.is_none() || self.policy()?.is_none() {
            return Err(Error::InvalidArgument(
                "this computer is not set up on a relay".into(),
            ));
        }
        // Off the relay first, as when signing out: if the new registration
        // fails, the previous account's access stays closed and the next
        // reconcile tries again (paused, with another account signed in).
        if !config.paused_signed_out {
            self.pause_signed_out().await?;
            config = self.require_config()?;
        }
        let (Some(url), Some(policy)) = (config.relay_url.clone(), self.policy()?) else {
            return Err(Error::InvalidArgument(
                "this computer is not set up on a relay".into(),
            ));
        };
        // The Spaces it provides were made for the previous account's
        // devices and are tied to its registration: they are not handed to
        // another account. It stays paused until they are deleted (or that
        // account signs in again).
        let provided = crate::provided::load_provided(&self.paths.dir)?;
        if !provided.is_empty() {
            return Err(Error::InvalidArgument(format!(
                "this computer still runs {} Space{} for the account that was signed in \
                 before; delete {} (or sign in to that account again) to share this \
                 computer with the account you are signed in to now",
                provided.len(),
                if provided.len() == 1 { "" } else { "s" },
                if provided.len() == 1 { "it" } else { "them" },
            )));
        }
        let relay = RelayClient::new(&url)?;
        let token = tokens.access_token().await?;
        let mut kept = self.registrations()?;
        // The registration being left, kept for its account.
        if !policy.owner.is_empty()
            && let (Some(id), Ok(machine_token)) = (
                config.machine_id.clone(),
                read_secret(&self.paths.machine_token()),
            )
        {
            let left = StoredRegistration {
                machine_id: id,
                machine_token,
            };
            if let Some(email) = policy.owner_email.as_deref().filter(|e| !e.is_empty()) {
                kept.insert(email_key(email), left.clone());
            }
            kept.insert(policy.owner.clone(), left);
        }
        let request = |id: String| RegisterRequest {
            id,
            name: config.name.clone(),
            allow: vec![],
            host: None,
            meta: host_meta(config.provide_spaces),
        };
        // This account's earlier registration of this computer, if any (the
        // token says whose it is: its subject, else its email). Another
        // account's id is never tried: if its record is gone from the relay
        // it would register here and clash with the saved one.
        //
        // A saved registration is never dropped for a new random id: that
        // would leave the old computer listed on the relay (a duplicate row
        // nobody can retire from here) and cut this computer off from
        // whatever is tied to its id. When the relay refuses it, the reason
        // is the answer, and the next check tries the same id again.
        let reg = match saved_registration(&kept, &token) {
            Some(earlier) => {
                let id = earlier.machine_id.clone();
                match relay
                    .register_as_machine(&token, Some(&earlier.machine_token), &request(id.clone()))
                    .await
                {
                    Ok(r) => r,
                    // The relay lost the record: the id is free, so the same
                    // computer takes it again (no machine token to show).
                    Err(Error::NotFound(_)) => {
                        relay
                            .register_as_machine(&token, None, &request(id.clone()))
                            .await?
                    }
                    Err(e @ (Error::Unauthenticated(_) | Error::PermissionDenied(_))) => {
                        return Err(refused_saved_registration(&id, e));
                    }
                    Err(e @ Error::Conflict(_)) => {
                        return Err(refused_saved_registration(&id, e));
                    }
                    Err(e) => return Err(e),
                }
            }
            None => {
                relay
                    .register_as_machine(&token, None, &request(random_hex(16)))
                    .await?
            }
        };
        // The new registration is kept before anything else can fail, so a
        // retry reuses it instead of making another machine.
        let current = StoredRegistration {
            machine_id: reg.machine.id.clone(),
            machine_token: reg.machine_token.clone(),
        };
        if let Some(email) = reg.machine.owner.email.as_deref().filter(|e| !e.is_empty()) {
            kept.insert(email_key(email), current.clone());
        }
        kept.insert(reg.machine.owner.id.clone(), current);
        self.save_registrations(&kept)?;
        // The relay's sharing state follows this computer's own choice
        // (a reused registration keeps whatever it had under its account;
        // a new one starts as sharing). Before anything local changes, so a
        // failure leaves this paused with the old owner and the next check
        // tries it all again.
        if config.sharing {
            relay
                .start_sharing(&reg.machine_token, &reg.machine.id)
                .await?;
        } else {
            relay
                .stop_sharing(&reg.machine_token, &reg.machine.id)
                .await?;
        }

        write_secret(&self.paths.machine_id, &format!("{}\n", reg.machine.id))?;
        write_secret(&self.paths.machine_token(), &reg.machine_token)?;
        if reg.jwks.is_null() {
            let _ = std::fs::remove_file(self.paths.relay_jwks());
        } else {
            write_json(&self.paths.relay_jwks(), &reg.jwks)?;
        }
        // The old machine's mesh key is bound to its machine id: a new
        // machine takes a new one, which the service makes on its start.
        let _ = std::fs::remove_file(self.paths.driver_data.join("mesh").join("identity.json"));
        let mut edges = Vec::new();
        self.update_policy(|p| {
            p.owner = reg.machine.owner.id.clone();
            p.owner_email = reg.machine.owner.email.clone();
            p.allow = vec![];
            p.viewers = vec![];
            // The share edges are in the previous owner's cloud, joined with
            // their tokens.
            edges = std::mem::take(&mut p.edges);
            // Still paused (not sharing) until the service is up.
            p.sharing = false;
        })?;
        for old in &edges {
            let _ = std::fs::remove_file(&old.token_file);
        }
        self.update_config(|c| c.machine_id = Some(reg.machine.id.clone()))?;
        // Committed: the active registration is not kept; the others are
        // (until here it stays kept, so a crash or a failed write retries
        // with it instead of making another machine).
        kept.remove(&reg.machine.owner.id);
        if let Some(email) = reg.machine.owner.email.as_deref() {
            kept.remove(&email_key(email));
        }
        self.save_registrations(&kept)?;
        // Registered for the new account and paused: resuming installs and
        // starts the service with the new registration (and keeps a stopped
        // host stopped on the relay), and is what a retry does if that fails.
        self.resume_signed_in(&reg.machine.owner.id).await
    }

    /// The registrations of this computer under accounts that are not the
    /// signed-in one (`<home>/host/registrations.json`, 0600). A file that
    /// can't be read is an error, never none: saving over it would lose the
    /// only tokens that can retire those computers.
    fn registrations(&self) -> Result<Registrations> {
        Ok(read_json(&self.paths.dir.join(REGISTRATIONS_FILE))?.unwrap_or_default())
    }

    fn save_registrations(&self, kept: &Registrations) -> Result<()> {
        let text = serde_json::to_string(kept).map_err(|e| Error::Internal(e.to_string()))?;
        write_secret(&self.paths.dir.join(REGISTRATIONS_FILE), &text)
    }

    /// Renames the machine and/or replaces its allowlist (relay mode; the
    /// account must own it).
    pub async fn update(
        &self,
        name: Option<String>,
        allow: Option<Vec<String>>,
        tokens: &dyn AccountTokens,
    ) -> Result<HostStatus> {
        let config = self.require_config()?;
        let (Some(url), Some(id)) = (config.relay_url, config.machine_id) else {
            return Err(Error::InvalidArgument(
                "name and allowlist live on the relay; this computer is in direct mode".into(),
            ));
        };
        let token = tokens.access_token().await?;
        RelayClient::new(&url)?
            .patch(
                &token,
                &id,
                &MachinePatch {
                    name: name.clone(),
                    allow: allow.clone(),
                    viewers: None,
                    sharing: None,
                    meta: None,
                },
            )
            .await?;
        if let Some(n) = name {
            self.update_config(|c| c.name = n)?;
        }
        if let Some(a) = allow {
            self.sync_policy_allow(&a)?;
        }
        self.status().await
    }

    /// Mirrors an allowlist changed on the relay into the driver policy
    /// (when this machine is set up in relay mode).
    pub fn sync_policy_allow(&self, allow: &[String]) -> Result<()> {
        self.update_policy(|p| p.allow = allow.to_vec())?;
        Ok(())
    }

    /// Mirrors both share lists changed on the relay into the driver
    /// policy, so the driver enforces a view-only share even before the
    /// relay's next assertion (when this machine is set up in relay mode).
    pub fn sync_policy_shares(&self, allow: &[String], viewers: &[String]) -> Result<()> {
        self.update_policy(|p| {
            p.allow = allow.to_vec();
            p.viewers = viewers.to_vec();
        })?;
        Ok(())
    }

    /// Unregisters from the relay (best effort: a relay that cannot be
    /// reached is reported after the local cleanup), uninstalls the service
    /// and deletes `<home>/host`. The machine id is kept so a later setup
    /// reuses it.
    pub async fn remove(&self) -> Result<()> {
        self.remove_inner(false, None).await
    }

    /// [`Self::remove`] that also takes the computer off the relay as its
    /// owner (`account`) when the relay refuses the computer's own token or
    /// the computer has none: removal never depends on the computer being
    /// able to prove itself. A relay that cannot be reached at all is
    /// retried later ([`Self::finish_removals`], and on every status).
    pub async fn remove_with_account(&self, account: &RemovalAccount<'_>) -> Result<()> {
        self.remove_inner(false, Some(account)).await
    }

    /// [`Self::remove`] for an uninstall of the app: the Spaces this machine
    /// provides do not stop it. Their relay machines (each Space joined the
    /// relay as its own) are unregistered too, so nothing stays reachable
    /// through the relay; the Spaces themselves are left as they are for
    /// the caller to turn off ([`Self::provided_spaces`]).
    pub async fn remove_for_uninstall(&self) -> Result<()> {
        self.remove_inner(true, None).await
    }

    /// The Spaces this host provides to the owner's other devices.
    pub fn provided_spaces(&self) -> Result<Vec<crate::provided::ProvidedSpace>> {
        crate::provided::load_provided(&self.paths.dir)
    }

    // ------------------------------------------------- the app's helper

    /// Moves the host service from the old hand-written LaunchAgent to the
    /// Cua Spaces app (its login item, under the app's own name), keeping the machine
    /// (config, machine id and token, policy, provided Spaces); see
    /// [`helper_migration`]. `app_version` is the app's (a failed move is
    /// not tried again by itself with the same version); `force` tries
    /// again anyway. Never fails for a move that did not work: the old
    /// agent is put back and the outcome says so (`rolled-back`).
    pub async fn migrate_service(
        &self,
        force: bool,
        app_version: &str,
    ) -> Result<ServiceMigration> {
        if let Err(e) = self.migrate_service_names() {
            tracing::warn!("could not move the host service to its own name: {e}");
        }
        let config = self.config()?;
        let app = self.helper_app();
        let legacy = self.legacy();
        let facts = MigrationFacts {
            helper_available: app.is_some(),
            configured: config.is_some(),
            runner: config
                .as_ref()
                .and_then(|c| RunnerKind::parse(&c.runner).ok()),
            paused: config.as_ref().is_some_and(|c| !c.wants_service()),
            legacy: legacy.found(),
            legacy_binary: self.paths.driver_bin().is_file(),
            last: read_json(&self.paths.dir.join(helper_migration::RECORD_FILE))
                .ok()
                .flatten(),
            app_version: app_version.to_string(),
            force,
        };
        let plan = helper_migration::plan(&facts);
        let (Some(app), Some(config)) = (app, config) else {
            if let MigrationPlan::Nothing(why) = plan {
                return Ok(ServiceMigration::new("not-needed", why, false));
            }
            return Ok(ServiceMigration::new(
                "not-needed",
                "nothing to move",
                false,
            ));
        };
        let launcher = service::app_helper_launcher(&app);
        match plan {
            MigrationPlan::Nothing(why) => Ok(ServiceMigration::new("not-needed", why, false)),
            MigrationPlan::KeepAfterFailure => Ok(ServiceMigration::new(
                "kept",
                format!(
                    "moving into the Cua Spaces app failed before with this version; the old host \
                     service keeps running (`{} host migrate --force` tries again)",
                    crate::cli()
                ),
                false,
            )),
            MigrationPlan::RemoveLeftovers => {
                self.retire_legacy()?;
                Ok(ServiceMigration::new(
                    "cleaned-up",
                    "removed what was left of the old host service",
                    false,
                ))
            }
            MigrationPlan::SwitchPaused => {
                self.update_config(|c| {
                    c.runner = RunnerKind::AppHelper.as_str().into();
                    c.driver_bin = launcher;
                })?;
                self.retire_legacy()?;
                self.record_migration("done", app_version, None);
                Ok(ServiceMigration::new(
                    "switched",
                    "the host service will run inside the Cua Spaces app when sharing resumes",
                    config.share_desktop,
                ))
            }
            MigrationPlan::Move => self.move_to_helper(config, &app, legacy, app_version).await,
        }
    }

    async fn move_to_helper(
        &self,
        config: HostConfig,
        app: &Path,
        legacy: Arc<dyn LegacyService>,
        app_version: &str,
    ) -> Result<ServiceMigration> {
        let helper = self.helper_manager(app);
        let mut next = config.clone();
        next.runner = RunnerKind::AppHelper.as_str().into();
        next.driver_bin = service::app_helper_launcher(app);
        let before = self.relay_session(&config).await;
        let found = legacy.found();
        self.record_migration("in-progress", app_version, None);

        // 1. The old agent out (its plist kept aside, so a restart in the
        //    middle never runs two services).
        if let Err(e) = legacy.bootout() {
            let why = format!("the old host service did not stop: {e}");
            self.record_migration("rolled-back", app_version, Some(&why));
            return Ok(ServiceMigration::new("rolled-back", why, false));
        }
        let plist = legacy.plist();
        let backup = self.paths.dir.join(helper_migration::LEGACY_PLIST_BACKUP);
        let moved = plist.is_file() && move_file(&plist, &backup).is_ok();

        // 2. The helper in, and proved.
        let mut result = helper.install(&self.service_spec(&next));
        if result.is_ok() {
            result = helper.start();
        }
        if result.is_ok() {
            result = self.verify_helper(helper.as_ref(), &next, before).await;
        }

        match result {
            Ok(()) => {
                self.update_config(|c| {
                    c.runner = next.runner.clone();
                    c.driver_bin = next.driver_bin.clone();
                })?;
                let _ = std::fs::remove_file(&backup);
                self.remove_legacy_binary();
                self.record_migration("done", app_version, None);
                let _ = crate::provided::audit(
                    &self.paths.dir,
                    "config",
                    "local",
                    &next.name,
                    "host service moved into the Cua Spaces app",
                );
                let needs = next.share_desktop && !self.missing_permissions(&next).is_empty();
                Ok(ServiceMigration::new(
                    "migrated",
                    "the host service now runs inside the Cua Spaces app; this machine kept its id, \
                     its registration and its Spaces",
                    needs,
                ))
            }
            Err(e) => {
                let _ = helper.uninstall();
                if moved {
                    let _ = move_file(&backup, &plist);
                }
                let mut why = format!("the Cua Spaces app's host service did not take over: {e}");
                if found.loaded
                    && let Err(e) = legacy.bootstrap()
                {
                    why.push_str(&format!(
                        "; restarting the old host service failed too: {e}"
                    ));
                }
                self.record_migration("rolled-back", app_version, Some(&why));
                Ok(ServiceMigration::new(
                    "rolled-back",
                    format!("{why}. The old host service runs as before."),
                    false,
                ))
            }
        }
    }

    /// Moves this home's host service off the names a build before CUA-3512
    /// registered it under (another home's: production's for a staging
    /// home set up without `CUA_HOME`, or a `CUA_HOME` hash) onto its own
    /// ([`service::ServiceNames`]), and puts back production's service when
    /// a staging setup had taken its place. Runs only for a runner that
    /// runs this home ([`service::ServiceNames::owns`]); production's own
    /// service is never touched. Returns the names it retired (none when
    /// there was nothing to move). Setup (also when nothing else changes)
    /// and [`Host::migrate_service`] run it.
    pub fn migrate_service_names(&self) -> Result<Vec<String>> {
        let Some(config) = self.config()? else {
            return Ok(Vec::new());
        };
        let runner = RunnerKind::parse(&config.runner).unwrap_or(RunnerKind::Auto);
        if runner == RunnerKind::AppHelper {
            return Ok(Vec::new());
        }
        let manager = self.manager(runner);
        let retired = manager.retire_legacy_names();
        // A stop by an older build left the service installed.
        if !config.wants_service() && manager.state().installed {
            manager.uninstall()?;
        }
        if retired.is_empty() {
            return Ok(retired);
        }
        tracing::info!(?retired, "moved this home's host service to its own name");
        if config.wants_service() {
            manager.install(&self.service_spec(&config))?;
            manager.start()?;
        }
        self.restore_default_home(&retired);
        Ok(retired)
    }

    /// Waits until the relay reports this machine online (relay mode), up to
    /// [`VerifyTiming::timeout`]. Fails with the reason and the driver's last
    /// log lines, so the app never says "Added" for a computer that stays
    /// offline (CUA-3513).
    async fn confirm_online(
        &self,
        config: &HostConfig,
        manager: &dyn ServiceManager,
    ) -> Result<()> {
        if config.mode != "relay" || config.relay_url.is_none() || config.machine_id.is_none() {
            return Ok(());
        }
        let mut t = self.verify;
        // `CUA_HOST_ONLINE_WAIT_SECS`: how long to wait (0: not at all, for
        // scripted setups against a relay the driver never joins).
        if let Some(secs) = std::env::var("CUA_HOST_ONLINE_WAIT_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
        {
            if secs == 0 {
                return Ok(());
            }
            t.timeout = std::time::Duration::from_secs(secs);
        }
        let start = std::time::Instant::now();
        loop {
            let last = if !manager.state().running {
                "the host service stopped"
            } else {
                match self.relay_session(config).await {
                    Some((true, _)) => return Ok(()),
                    Some((false, _)) => "the relay does not see it yet",
                    None => "the relay did not answer",
                }
            };
            if start.elapsed() >= t.timeout {
                let tail = log_tail(&self.paths.log());
                return Err(Error::Service(format!(
                    "the host service started, but this computer did not come online for \
                     your other devices within {} s ({last}). It keeps trying; `{} host \
                     status` shows when it is online. Last log lines: {}",
                    t.timeout.as_secs(),
                    crate::cli(),
                    if tail.is_empty() { "none" } else { &tail }
                )));
            }
            tokio::time::sleep(t.poll).await;
        }
    }

    /// After this home's service was retired from the production names
    /// (a build before CUA-3512 set a staging host up under them and so
    /// replaced the production host), puts the production home's service
    /// back as its own setup made it. Best effort, logged.
    fn restore_default_home(&self, retired: &[String]) {
        let names = self.service_names();
        if retired.is_empty() || names.is_default() {
            return;
        }
        let channel = names.channel;
        let user = user_home(&self.home);
        let default_home = channel.home_dir_name();
        let default_home = match channel.home_subdir(channel.default_env()) {
            Some(sub) => user.join(default_home).join(sub),
            None => user.join(default_home),
        };
        let default = Host::new(&default_home);
        let default_names = default.service_names();
        let took_default = retired.iter().any(|r| {
            [
                default_names.systemd_unit(),
                default_names.launchd_label(),
                default_names.windows_task(),
                default_names.windows_run_value(),
            ]
            .contains(r)
        });
        if !took_default {
            return;
        }
        let Ok(Some(config)) = default.config() else {
            return;
        };
        if !config.wants_service() {
            return;
        }
        let runner = RunnerKind::parse(&config.runner).unwrap_or(RunnerKind::Auto);
        if runner == RunnerKind::AppHelper {
            return;
        }
        let manager = default.manager(runner);
        let spec = default.service_spec(&config);
        match manager.install(&spec).and_then(|()| manager.start()) {
            Ok(()) => tracing::info!(
                home = %default_home.display(),
                "restored the production host service a staging setup had replaced"
            ),
            Err(e) => tracing::warn!(
                home = %default_home.display(),
                "could not restore the production host service: {e}"
            ),
        }
    }

    /// The relay's view of this machine's session: `(online, connected_at)`
    /// (relay mode; `None` when it could not be read). Read fresh, never
    /// the remembered answer [`Host::status`] shows during a hiccup.
    async fn relay_session(&self, config: &HostConfig) -> Option<(bool, Option<u64>)> {
        let (Some(url), Some(id)) = (&config.relay_url, &config.machine_id) else {
            return None;
        };
        if config.mode != "relay" || config.paused_signed_out {
            return None;
        }
        self.relay_machine(url, id)
            .await
            .ok()
            .map(|m| (m.online, m.connected_at))
    }

    /// The helper keeps running, and, when the old service was online at
    /// the relay, a new session of this machine is online there.
    async fn verify_helper(
        &self,
        helper: &dyn ServiceManager,
        config: &HostConfig,
        before: Option<(bool, Option<u64>)>,
    ) -> Result<()> {
        let t = self.verify;
        let start = std::time::Instant::now();
        let mut stable_since: Option<std::time::Instant> = None;
        let was_online = matches!(before, Some((true, _)));
        let mut last = "it did not start".to_string();
        loop {
            if helper.state().running {
                let since = *stable_since.get_or_insert_with(std::time::Instant::now);
                if since.elapsed() >= t.stable {
                    match self.relay_session(config).await {
                        Some((true, at))
                            if !was_online || at.is_none() || at != before.and_then(|b| b.1) =>
                        {
                            return Ok(());
                        }
                        _ if !was_online && start.elapsed() >= t.offline_grace => return Ok(()),
                        Some(_) => last = "it is not online at the relay yet".into(),
                        None if was_online => last = "the relay did not answer".into(),
                        None => {}
                    }
                }
            } else {
                if stable_since.is_some() {
                    last = "it stopped after starting".into();
                }
                stable_since = None;
            }
            if start.elapsed() >= t.timeout {
                return Err(Error::Service(format!(
                    "{last} (checked for {} s)",
                    t.timeout.as_secs()
                )));
            }
            tokio::time::sleep(t.poll).await;
        }
    }

    /// Stops and removes the old LaunchAgent and its binary (the helper
    /// replaced them).
    fn retire_legacy(&self) -> Result<()> {
        let legacy = self.legacy();
        legacy.bootout()?;
        let plist = legacy.plist();
        if plist.is_file() {
            std::fs::remove_file(&plist)?;
        }
        self.remove_legacy_binary();
        Ok(())
    }

    fn remove_legacy_binary(&self) {
        let bin = self.paths.driver_bin();
        let _ = std::fs::remove_file(&bin);
        if let Some(dir) = bin.parent() {
            // Only when empty.
            let _ = std::fs::remove_dir(dir);
        }
    }

    fn record_migration(&self, state: &str, app_version: &str, reason: Option<&str>) {
        let _ = write_json(
            &self.paths.dir.join(helper_migration::RECORD_FILE),
            &MigrationRecord {
                state: state.into(),
                app_version: app_version.into(),
                at_ms: now_ms(),
                reason: reason.map(Into::into),
            },
        );
    }

    async fn remove_inner(
        &self,
        uninstalling: bool,
        account: Option<&RemovalAccount<'_>>,
    ) -> Result<()> {
        let Some(config) = self.config()? else {
            return Ok(());
        };
        // Spaces it provides would keep running with nobody to delete them.
        let provided = crate::provided::load_provided(&self.paths.dir)?;
        if !provided.is_empty() && !uninstalling {
            return Err(Error::InvalidArgument(format!(
                "this computer still provides {} Space{} ({}); delete {} first (`{} spaces delete <local:name>`)",
                provided.len(),
                if provided.len() == 1 { "" } else { "s" },
                provided
                    .iter()
                    .map(|p| p.local_space.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                if provided.len() == 1 { "it" } else { "them" },
                crate::cli(),
            )));
        }
        // Everything of this computer that is listed on a relay. Written
        // down before anything is deleted, outside the directory removed
        // below, so a relay that cannot be reached (or refuses the
        // computer's token) never leaves a row nobody can retire: the
        // removal is retried, and by the account when the token is refused.
        let mut targets: Vec<PendingRemoval> = Vec::new();
        let mut want = |url: &str, id: &str, token: String| {
            if url.is_empty() || id.is_empty() || targets.iter().any(|t| t.same(url, id)) {
                return;
            }
            targets.push(PendingRemoval::new(url, id, token));
        };
        if uninstalling {
            for space in &provided {
                want(
                    &space.relay_url,
                    &space.relay_machine,
                    space.machine_token.clone(),
                );
            }
        }
        if let (Some(url), Some(id)) = (&config.relay_url, &config.machine_id) {
            want(
                url,
                id,
                read_secret(&self.paths.machine_token()).unwrap_or_default(),
            );
        }
        // Its registrations under other accounts go too: nothing of this
        // computer stays listed anywhere.
        if let Some(url) = &config.relay_url {
            let kept = match self.registrations() {
                // Uninstalling goes on without them.
                Err(e) if uninstalling => {
                    tracing::warn!("this computer's other registrations stay listed: {e}");
                    Registrations::default()
                }
                kept => kept?,
            };
            for r in kept.values() {
                want(url, &r.machine_id, r.machine_token.clone());
            }
        }
        for t in &targets {
            // A bad relay URL is the caller's mistake, not a relay failure.
            RelayClient::new(&t.relay_url)?;
        }
        self.add_pending_removals(&targets)?;
        // The account is signed in for the relay this computer is on. Removals
        // that still wait for one it left earlier are not its business.
        let left = self
            .run_removals(config.relay_url.as_deref().zip(account), None)
            .await;
        self.manager_for_config(&config).uninstall()?;
        if config.runner == RunnerKind::AppHelper.as_str() {
            // Whatever an interrupted move left of the old agent.
            let _ = self.retire_legacy();
        }
        remove_dir_retrying(&self.paths.dir).await?;
        match left
            .into_iter()
            .find(|l| targets.iter().any(|t| t.same(&l.relay_url, &l.machine_id)))
        {
            Some(l) => Err(Error::Relay(format!(
                "removed locally, but the relay could not be told: {}. Cua will take it off \
                 your account the next time it reaches the relay.",
                l.last_error
                    .as_deref()
                    .unwrap_or("the relay did not answer"),
            ))),
            None => Ok(()),
        }
    }

    // ------------------------------------------- removals the relay missed

    fn pending_removals_path(&self) -> PathBuf {
        // Beside the machine id, not under `<home>/host`, which a removal
        // deletes.
        self.paths.driver_data.join(PENDING_REMOVALS_FILE)
    }

    fn try_pending_removals(&self) -> Result<Vec<PendingRemoval>> {
        Ok(read_json(&self.pending_removals_path())?.unwrap_or_default())
    }

    fn read_pending_removals(&self) -> Vec<PendingRemoval> {
        self.try_pending_removals().unwrap_or_else(|e| {
            tracing::warn!("the pending relay removals can't be read: {e}");
            Vec::new()
        })
    }

    fn save_pending_removals(&self, pending: &[PendingRemoval]) -> Result<()> {
        let path = self.pending_removals_path();
        if pending.is_empty() {
            let _ = std::fs::remove_file(&path);
            return Ok(());
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        write_json(&path, &pending)
    }

    /// Reads, changes with `f` and saves the pending removals as one step, so
    /// a removal queued while others are being finished (here or in another
    /// process) is never written over. Neither is a file that can't be read.
    fn update_pending_removals(&self, f: impl FnOnce(&mut Vec<PendingRemoval>)) -> Result<()> {
        let _one = self.lock(PENDING_REMOVALS_LOCK)?;
        let mut pending = self.try_pending_removals()?;
        f(&mut pending);
        self.save_pending_removals(&pending)
    }

    fn add_pending_removals(&self, targets: &[PendingRemoval]) -> Result<()> {
        if targets.is_empty() {
            return Ok(());
        }
        self.update_pending_removals(|pending| {
            for t in targets {
                match pending
                    .iter_mut()
                    .find(|p| p.same(&t.relay_url, &t.machine_id))
                {
                    // The newest token wins.
                    Some(p) => {
                        if !t.machine_token.is_empty() {
                            p.machine_token = t.machine_token.clone();
                        }
                    }
                    None => pending.push(t.clone()),
                }
            }
        })
    }

    /// The computers (relay URL, machine id) whose removal from a relay is
    /// still waiting to reach it.
    pub fn pending_removals(&self) -> Vec<(String, String)> {
        self.read_pending_removals()
            .into_iter()
            .map(|p| (p.relay_url, p.machine_id))
            .collect()
    }

    /// Takes off the relay every computer a removal could not reach it for
    /// (this computer's earlier registrations whose delete failed because
    /// the relay was unreachable or refused its token): first with the
    /// computer's own token, then, with `account` (and the URL of the relay
    /// it is signed in for, the only one that is shown it), as the owner.
    /// One that this computer has since registered again is never touched.
    /// Returns the removals still waiting.
    pub async fn finish_removals(
        &self,
        account: Option<(&str, &RemovalAccount<'_>)>,
    ) -> Vec<PendingRemoval> {
        let live = self
            .config()
            .ok()
            .flatten()
            .and_then(|c| match (c.relay_url, c.machine_id) {
                (Some(u), Some(i)) => Some((u, i)),
                _ => None,
            });
        self.run_removals(account, live).await
    }

    /// `live` is this computer's registration now: it is never deleted.
    /// `account` comes with the relay it is signed in for, and its tokens are
    /// never sent to another one: a computer that moved can still have
    /// removals waiting at the relay it left.
    async fn run_removals(
        &self,
        account: Option<(&str, &RemovalAccount<'_>)>,
        live: Option<(String, String)>,
    ) -> Vec<PendingRemoval> {
        for p in self.read_pending_removals() {
            // Registered again since (setup reuses the id): it is live, not
            // a leftover.
            let is_live = live.as_ref().is_some_and(|(url, id)| p.same(url, id));
            let account = account
                .filter(|(relay, _)| p.same(relay, &p.machine_id))
                .map(|(_, account)| account);
            let failed = if is_live {
                None
            } else {
                p.try_delete(account).await.err().map(|e| e.to_string())
            };
            if let Some(e) = &failed {
                tracing::warn!(machine = %p.machine_id, "relay removal still pending: {e}");
            }
            // A year of refusals is an answer: stop asking.
            let give_up = now_ms().saturating_sub(p.since_ms) >= PENDING_REMOVAL_GIVE_UP_MS;
            // Saved one by one, and only this one: others may be queued while
            // the relay is asked, and the caller may stop waiting.
            let saved = self.update_pending_removals(|pending| {
                let queued = |q: &PendingRemoval| {
                    q.same(&p.relay_url, &p.machine_id) && q.machine_token == p.machine_token
                };
                match failed {
                    Some(e) if !give_up => {
                        if let Some(q) = pending.iter_mut().find(|q| queued(q)) {
                            q.last_error = Some(e);
                        }
                    }
                    _ => pending.retain(|q| !queued(q)),
                }
            });
            if let Err(e) = saved {
                tracing::warn!("could not save the pending relay removals: {e}");
            }
        }
        self.read_pending_removals()
    }

    /// [`Host::finish_removals`] from [`Host::status`]: with the computer's
    /// own tokens only, at most once a minute, and only when something is
    /// waiting (a status is asked for often).
    async fn retry_pending_removals(&self) {
        static LAST: std::sync::Mutex<
            Option<std::collections::HashMap<PathBuf, std::time::Instant>>,
        > = std::sync::Mutex::new(None);
        let path = self.pending_removals_path();
        if !path.is_file() {
            return;
        }
        {
            let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
            let last = last.get_or_insert_with(Default::default);
            if last
                .get(&path)
                .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(60))
            {
                return;
            }
            last.insert(path, std::time::Instant::now());
        }
        let _ = tokio::time::timeout(REMOVALS_WAIT, self.finish_removals(None)).await;
    }
}

/// Refuses an explicit display name that differs from `existing`'s name unless
/// `allow_rename` is true.
fn check_rename_against(
    existing: Option<&HostConfig>,
    requested: Option<&str>,
    allow_rename: bool,
) -> Result<()> {
    if allow_rename {
        return Ok(());
    }
    let Some(requested) = requested.map(str::trim).filter(|n| !n.is_empty()) else {
        return Ok(());
    };
    let Some(current) = existing.map(|c| c.name.trim()).filter(|n| !n.is_empty()) else {
        return Ok(());
    };
    if current == requested {
        return Ok(());
    }
    Err(Error::InvalidArgument(format!(
        "refusing to rename this computer from {current:?} to {requested:?}: `--name` sets \
         this computer's own Spaces display name (not a remote computer or Space). To set up \
         another computer or bot host, run `{cli} host setup` on that machine instead (or name \
         a new Space with `{cli} spaces create --name`). To rename this computer, pass `--rename` \
         (for example `{cli} host setup --name {requested:?} --rename`) or use `{cli} spaces rename`.",
        cli = crate::cli(),
    )))
}

/// Renames `from` to `to`, copying across volumes.
fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    if let Some(dir) = to.parent() {
        std::fs::create_dir_all(dir)?;
    }
    match std::fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(_) => {
            std::fs::copy(from, to)?;
            std::fs::remove_file(from)
        }
    }
}

/// How long [`Host::status`] keeps the relay's last answer about this
/// machine while the relay is briefly unreachable, before it shows the
/// failure ("Needs attention"). A relay deploy replaces its one pod, and
/// the proxy in front of it answers 503 for about 20 s meanwhile; the
/// host service reconnects on its own.
pub const RELAY_HICCUP_GRACE: std::time::Duration = std::time::Duration::from_secs(120);

/// The relay's last answer about each machine (relay URL, machine id),
/// and when it came.
type RelayViews = std::collections::HashMap<(String, String), (std::time::Instant, crate::Machine)>;
static RELAY_VIEWS: std::sync::Mutex<Option<RelayViews>> = std::sync::Mutex::new(None);

/// `read` (the relay's answer about machine `id`), remembered when it
/// worked; a transient failure ([`Error::is_transient`]) within
/// [`RELAY_HICCUP_GRACE`] of the last answer gets that answer instead.
fn recall_relay_view(url: &str, id: &str, read: Result<crate::Machine>) -> Result<crate::Machine> {
    let key = (url.to_string(), id.to_string());
    let mut views = RELAY_VIEWS.lock().unwrap_or_else(|e| e.into_inner());
    let views = views.get_or_insert_with(Default::default);
    match read {
        Ok(m) => {
            views.insert(key, (std::time::Instant::now(), m.clone()));
            Ok(m)
        }
        Err(e) if e.is_transient() => match views.get(&key) {
            Some((at, m)) if at.elapsed() < RELAY_HICCUP_GRACE => {
                tracing::debug!("relay status read failed; showing its last answer: {e}");
                Ok(m.clone())
            }
            _ => Err(e),
        },
        Err(e) => Err(e),
    }
}

/// `account` (an id, or an email) is the policy's owner. An empty
/// `account` or owner says nothing, and is taken as the owner.
pub fn owned_by(policy: &HostPolicy, account: &str) -> bool {
    let account = account.trim();
    if account.is_empty() || policy.owner.is_empty() {
        return true;
    }
    policy.owner == account
        || policy
            .owner_email
            .as_deref()
            .is_some_and(|e| e.eq_ignore_ascii_case(account))
}

/// What a setup that fails has done so far ([`Host::setup_inner`] undoes
/// it on a machine that was not set up before).
#[derive(Default)]
struct SetupProgress {
    /// The relay registration, with its machine token.
    registered: Option<PendingRemoval>,
    /// The runner a service was installed with.
    service: Option<RunnerKind>,
}

/// Before a service is installed to restart it forever (and, on Linux,
/// before the relay is asked): a binary whose shared libraries are missing
/// never starts, and one whose libraries could not be checked is not
/// taken to be fine.
fn check_libraries(bin: &Path) -> Result<()> {
    if !cfg!(target_os = "linux") {
        return Ok(());
    }
    let missing = ldd_missing_libraries(bin, std::process::Command::new("ldd").arg(bin).output())?;
    if missing.is_empty() {
        Ok(())
    } else {
        Err(Error::Service(missing_libraries_message(&missing)))
    }
}

/// Shared libraries `bin` needs and the system lacks, from what `ldd bin`
/// did (`output`). An `ldd` that could not run, or failed for any reason
/// but `bin` being a static (or script) executable, is an error, never "no
/// missing libraries".
fn ldd_missing_libraries(
    bin: &Path,
    output: std::io::Result<std::process::Output>,
) -> Result<Vec<String>> {
    let o = output.map_err(|e| {
        Error::Service(format!(
            "could not check the shared libraries cua-spacesd needs: `ldd` did not run ({e}). \
             Install it (on Debian or Ubuntu: sudo apt install libc-bin) and run `{} host setup` again.",
            crate::cli()
        ))
    })?;
    let stdout = String::from_utf8_lossy(&o.stdout);
    let stderr = String::from_utf8_lossy(&o.stderr);
    let missing = parse_missing_libraries(&stdout);
    if !missing.is_empty()
        || o.status.success()
        || stdout.contains("not a dynamic executable")
        || stderr.contains("not a dynamic executable")
    {
        return Ok(missing);
    }
    let why = [stderr.trim(), stdout.trim()]
        .into_iter()
        .find(|s| !s.is_empty())
        .map_or_else(|| o.status.to_string(), str::to_string);
    Err(Error::Service(format!(
        "could not check the shared libraries cua-spacesd needs: `ldd {}` failed: {why}",
        bin.display()
    )))
}

/// The `name => not found` lines of `ldd` output.
fn parse_missing_libraries(ldd: &str) -> Vec<String> {
    ldd.lines()
        .filter(|l| l.contains("not found"))
        .filter_map(|l| l.split("=>").next())
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
        .collect()
}

fn missing_libraries_message(missing: &[String]) -> String {
    let hint = if missing
        .iter()
        .any(|m| m.starts_with("libX") || m.starts_with("libxcb"))
    {
        " On Debian or Ubuntu: sudo apt install libxi6 libxtst6 libx11-6 libxcb1 (the host service links the X libraries even without a desktop)."
    } else {
        ""
    };
    format!(
        "cua-spacesd cannot start: this machine lacks {}.{hint} Install them and run `{} host setup` again.",
        missing.join(", "),
        crate::cli()
    )
}

/// Starts `manager` and confirms it stays running, stopping any partially
/// started service if confirmation fails.
async fn start_and_confirm(
    manager: &dyn crate::service::ServiceManager,
    log: &Path,
    timing: Option<(std::time::Duration, std::time::Duration)>,
) -> Result<()> {
    manager.start()?;
    if let Err(e) = confirm_running(manager, log, timing).await {
        let _ = manager.stop();
        return Err(e);
    }
    Ok(())
}

/// After starting the service: it must still be running a few seconds
/// later (a service that exits at once is restarted by its runner and looks
/// "activating"), or setup fails with the reason instead of reporting
/// success.
async fn confirm_running(
    manager: &dyn crate::service::ServiceManager,
    log: &Path,
    timing: Option<(std::time::Duration, std::time::Duration)>,
) -> Result<()> {
    if manager.state().kind == "fake" {
        return Ok(());
    }
    let ms = |var: &str, default: u64| {
        std::env::var(var)
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(default)
    };
    // First it must start. A freshly downloaded driver can take seconds to
    // appear (Windows scans a new executable on its first run), so a check
    // a second after the start found no process and reported a host that
    // then ran (CUA-3513).
    let (start_wait, settle_dur) = timing.unwrap_or_else(|| {
        (
            std::time::Duration::from_millis(ms("CUA_HOST_START_WAIT_MS", 20_000)),
            std::time::Duration::from_millis(ms("CUA_HOST_START_SETTLE_MS", 4000)),
        )
    });
    let started = std::time::Instant::now();
    while !manager.state().running {
        if started.elapsed() >= start_wait {
            let st = manager.state();
            let tail = log_tail(log);
            return Err(Error::Service(format!(
                "the host service did not start within {} s ({}); last log lines: {}",
                start_wait.as_secs(),
                st.detail.trim(),
                if tail.is_empty() { "none" } else { &tail }
            )));
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    // Then it must stay up.
    let step = (settle_dur / 3).max(std::time::Duration::from_millis(1));
    for _ in 0..3 {
        tokio::time::sleep(step).await;
        let st = manager.state();
        if !st.running {
            let tail = log_tail(log);
            return Err(Error::Service(format!(
                "the host service did not stay running ({}); last log lines: {}",
                st.detail.trim(),
                if tail.is_empty() { "none" } else { &tail }
            )));
        }
    }
    Ok(())
}

/// The last 3 lines of the driver's log, joined with ` | ` ("" when none).
///
/// Reads only the log's end: nothing rotates it, so on a host up for months
/// it can be larger than memory.
fn log_tail(log: &Path) -> String {
    use std::io::{Read as _, Seek as _};
    const TAIL_BYTES: u64 = 16 * 1024;
    let read = || -> std::io::Result<Vec<u8>> {
        let mut f = std::fs::File::open(log)?;
        let start = f.metadata()?.len().saturating_sub(TAIL_BYTES);
        f.seek(std::io::SeekFrom::Start(start))?;
        let mut end = Vec::new();
        f.take(TAIL_BYTES).read_to_end(&mut end)?;
        Ok(end)
    };
    let end = read().unwrap_or_default();
    let text = String::from_utf8_lossy(&end);
    let mut lines: Vec<&str> = text.lines().rev().take(3).collect();
    lines.reverse();
    lines.join(" | ")
}

/// Locates (or downloads) cua-spacesd and installs it at `dest`.
async fn install_driver(explicit: Option<&Path>, dest: &Path) -> Result<()> {
    let source = driver::locate(explicit)?;
    match &source {
        DriverSource::Download(url) => tracing::info!(%url, "downloading cua-spacesd"),
        DriverSource::Release { version, url, .. } => {
            tracing::info!(%version, %url, "downloading cua-spacesd")
        }
        DriverSource::Local(_) => {}
    }
    driver::install_to(&source, dest).await
}

/// `remove_dir_all`, retried for up to 5 s: Windows releases a stopped
/// driver's files (its exe, driver.log) a moment after it exits (CUA-1749).
async fn remove_dir_retrying(dir: &Path) -> std::io::Result<()> {
    let mut tries = 0;
    loop {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) if tries >= 20 => return Err(e),
            Err(_) => {
                tries += 1;
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_refused_registration_is_named_whatever_its_id_holds() {
        let e = super::refused_saved_registration(
            "machine\u{e9}-1",
            super::Error::Conflict("taken".into()),
        );
        assert!(e.to_string().contains("(machine\u{e9})"), "{e}");
    }

    #[test]
    fn missing_libraries_are_read_from_ldd() {
        let out = "\tlinux-vdso.so.1 (0x00007ffd)\n\tlibXi.so.6 => not found\n\tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x1)\n\tlibXtst.so.6 => not found\n";
        assert_eq!(
            super::parse_missing_libraries(out),
            vec!["libXi.so.6", "libXtst.so.6"]
        );
        let m = super::missing_libraries_message(&["libXi.so.6".into()]);
        assert!(m.contains("libXi.so.6") && m.contains("apt install"));
        assert!(super::parse_missing_libraries("\tlibc.so.6 => /lib/libc.so.6\n").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn an_ldd_that_cannot_check_is_an_error_not_no_missing_libraries() {
        use std::os::unix::process::ExitStatusExt;
        let bin = std::path::Path::new("/opt/cua-spacesd");
        let out = |code: i32, stdout: &str, stderr: &str| {
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(code << 8),
                stdout: stdout.as_bytes().to_vec(),
                stderr: stderr.as_bytes().to_vec(),
            })
        };
        // No ldd at all.
        let e = super::ldd_missing_libraries(
            bin,
            Err(std::io::Error::new(std::io::ErrorKind::NotFound, "no ldd")),
        )
        .unwrap_err();
        assert!(
            matches!(&e, crate::Error::Service(m) if m.contains("`ldd` did not run")),
            "{e}"
        );
        // ldd ran and failed.
        let e = super::ldd_missing_libraries(
            bin,
            out(1, "", "ldd: /opt/cua-spacesd: Permission denied"),
        )
        .unwrap_err();
        assert!(
            matches!(&e, crate::Error::Service(m) if m.contains("Permission denied")),
            "{e}"
        );
        // A static binary has nothing to miss; missing ones are named.
        assert!(
            super::ldd_missing_libraries(bin, out(1, "", "\tnot a dynamic executable\n"))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            super::ldd_missing_libraries(bin, out(0, "\tlibXi.so.6 => not found\n", "")).unwrap(),
            vec!["libXi.so.6"]
        );
        assert!(
            super::ldd_missing_libraries(bin, out(0, "\tlibc.so.6 => /lib/libc.so.6\n", ""))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_host_registers_its_os_and_arch() {
        // A pool host's cloud, as its cloud-init names it; anything else is
        // left out.
        assert_eq!(
            super::cloud_word(Some(" Hetzner ".into())).as_deref(),
            Some("hetzner")
        );
        assert_eq!(super::cloud_word(Some("aws; rm".into())), None);
        assert_eq!(super::cloud_word(Some(String::new())), None);
        assert_eq!(super::cloud_word(None), None);
        let meta = super::host_meta(true);
        assert_eq!(meta[super::META_PROVIDES_SPACES], "on");
        #[cfg(target_os = "macos")]
        assert_eq!(meta[super::META_OS], "macos");
        #[cfg(target_os = "linux")]
        assert_eq!(meta[super::META_OS], "linux");
        #[cfg(target_arch = "aarch64")]
        assert_eq!(meta[super::META_ARCH], "arm64");
        #[cfg(target_arch = "x86_64")]
        assert_eq!(meta[super::META_ARCH], "amd64");
    }

    #[test]
    fn person_name_keeps_real_names_and_shortens_host_names() {
        use super::person_name;
        // Device test, 10 Nov: a hosted Mac's Computer Name is its full host name.
        assert_eq!(person_name("mac-mini-01.example.com"), "mac-mini-01");
        assert_eq!(
            person_name("Dillons-MacBook-Pro-2.local"),
            "Dillons-MacBook-Pro-2"
        );
        assert_eq!(person_name("Mac.localdomain"), "Mac");
        assert_eq!(person_name("Ada's MacBook Pro"), "Ada's MacBook Pro");
        assert_eq!(person_name("Ada's Mac v2.1"), "Ada's Mac v2.1");
        assert_eq!(person_name("studio"), "studio");
        assert_eq!(person_name("10.0.0.5"), "10.0.0.5");
        assert_eq!(person_name("  build.example.com  "), "build");
        assert_eq!(person_name(".hidden"), ".hidden");
    }

    #[test]
    fn strip_local_suffix_drops_mdns_and_localdomain() {
        use super::strip_local_suffix;
        assert_eq!(strip_local_suffix("Mac.localdomain"), "Mac");
        assert_eq!(
            strip_local_suffix("Dillons-MacBook-Pro-2.local"),
            "Dillons-MacBook-Pro-2"
        );
        assert_eq!(strip_local_suffix("box.LOCAL"), "box");
        assert_eq!(strip_local_suffix("build.example.com"), "build.example.com");
        assert_eq!(strip_local_suffix(".local"), ".local");
        assert_eq!(strip_local_suffix("  ci  "), "ci");
    }

    use super::*;

    #[test]
    fn machine_ids_match_the_relay_rule() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spacesd/id");
        let id = load_or_create_machine_id(&path).unwrap();
        assert!(valid_machine_id(&id), "{id}");
        assert_eq!(load_or_create_machine_id(&path).unwrap(), id);
        std::fs::write(&path, "NOT VALID").unwrap();
        assert_ne!(load_or_create_machine_id(&path).unwrap(), "NOT VALID");
    }

    #[test]
    fn local_network_is_asked_of_macs_that_provide_spaces() {
        let d = Path::new("/Users/me/.cua/host/bin/cua-spacesd");
        assert!(local_network_hint("linux", true, d).is_none());
        assert!(local_network_hint("macos", false, d).is_none());
        let h = local_network_hint("macos", true, d).unwrap();
        assert_eq!(h.id, "local-network");
        assert!(h.settings_url.ends_with("Privacy_LocalNetwork"));
        assert!(
            h.instructions
                .contains("cua-spacesd (/Users/me/.cua/host/bin/cua-spacesd)")
        );
        assert!(
            h.instructions
                .contains("Privacy & Security → Local Network")
        );
        assert!(h.instructions.contains("`cua-spaces daemon stop`"));
    }

    #[test]
    fn permission_hints_name_the_app_helper() {
        let helper = Path::new("/Applications/Cua Spaces.app/Contents/MacOS/CuaSpacesMac");
        for h in permission_hints("macos", helper) {
            assert!(
                h.instructions.contains("turn on Cua Spaces,"),
                "{}",
                h.instructions
            );
            assert!(
                !h.instructions.contains("cua-spacesd"),
                "{}",
                h.instructions
            );
        }
        let ln = local_network_hint("macos", true, helper).unwrap();
        assert!(
            ln.instructions.contains("Allow Cua Spaces to find devices"),
            "{}",
            ln.instructions
        );
        let old = Path::new("/Users/ada/.cua/host/bin/cua-spacesd");
        for h in permission_hints("macos", old) {
            assert!(
                h.instructions
                    .contains("cua-spacesd (/Users/ada/.cua/host/bin/cua-spacesd)"),
                "{}",
                h.instructions
            );
        }
    }

    #[test]
    fn permission_hints_only_on_macos() {
        assert!(permission_hints("linux", Path::new("/x")).is_empty());
        let mac = permission_hints("macos", Path::new("/x/cua-spacesd"));
        assert_eq!(mac.len(), 2);
        assert!(mac[0].settings_url.contains("Privacy_ScreenCapture"));
        assert!(mac[1].settings_url.contains("Privacy_Accessibility"));
    }

    #[test]
    fn direct_urls() {
        assert_eq!(direct_url("10.0.0.5:3211").unwrap(), "http://10.0.0.5:3211");
        assert_eq!(direct_url("[::1]:3211").unwrap(), "http://[::1]:3211");
        assert!(direct_url("0.0.0.0:3211").unwrap().ends_with(":3211"));
        assert!(direct_url("nope").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn secrets_are_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a/secret");
        write_secret(&p, "s").unwrap();
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(read_secret(&p).unwrap(), "s");
    }

    #[cfg(unix)]
    #[test]
    fn secret_writes_replace_atomically_and_never_follow_a_planted_temp() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("machine-token");
        // The old fixed temp name, pre-created as a symlink and as a
        // world-readable file, must not be written through.
        let outside = dir.path().join("outside");
        std::fs::write(&outside, "untouched").unwrap();
        std::os::unix::fs::symlink(&outside, p.with_extension("tmp")).unwrap();
        write_secret(&p, "first").unwrap();
        write_secret(&p, "second").unwrap();
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "untouched");
        assert_eq!(read_secret(&p).unwrap(), "second");
        assert!(
            !std::fs::symlink_metadata(&p)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // No temp files are left behind.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp") && n.starts_with('.'))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[cfg(unix)]
    #[test]
    fn machine_id_is_written_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x/machine-id");
        let id = load_or_create_machine_id(&p).unwrap();
        assert!(valid_machine_id(&id));
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn share_edges_go_into_the_policy_with_owner_only_token_files() {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(dir.path());
        // No host policy: nothing to join with.
        assert!(
            !host
                .set_share_edges(&[("wss://e.example".into(), "t".into())])
                .unwrap()
        );
        std::fs::create_dir_all(dir.path().join("host")).unwrap();
        std::fs::write(host.paths.policy(), r#"{"owner":"acct-1"}"#).unwrap();
        let edges = [(
            "wss://ec2-1-2-3-4.compute.amazonaws.com".to_string(),
            "secret".to_string(),
        )];
        assert!(host.set_share_edges(&edges).unwrap());
        // The same edges again: no change.
        assert!(!host.set_share_edges(&edges).unwrap());
        let p = host.policy().unwrap().unwrap();
        assert_eq!(p.edges.len(), 1);
        assert!(p.shares && p.shares_gateway.is_some());
        assert!(valid_machine_id(&p.edges[0].machine_id));
        let tf = &p.edges[0].token_file;
        assert_eq!(std::fs::read_to_string(tf).unwrap().trim(), "secret");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(tf).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        // The token is never in the policy itself.
        assert!(
            !std::fs::read_to_string(host.paths.policy())
                .unwrap()
                .contains("secret")
        );
        // Leaving every edge removes the token file.
        assert!(host.set_share_edges(&[]).unwrap());
        assert!(host.policy().unwrap().unwrap().edges.is_empty());
        assert!(!tf.exists());
    }

    /// Only the log's end is read, whatever came before it: here far more
    /// than fits, and a byte that is not text.
    #[test]
    fn the_log_tail_reads_only_the_end() {
        use std::io::{Seek as _, Write as _};
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("driver.log");
        let mut f = std::fs::File::create(&log).unwrap();
        // Sparse: takes no disk, but reading it whole would take 1 GiB.
        f.seek(std::io::SeekFrom::Start(1 << 30)).unwrap();
        f.write_all(b"\xff\none\ntwo\nthree\nfour\n").unwrap();
        assert_eq!(super::log_tail(&log), "two | three | four");
        assert_eq!(super::log_tail(&dir.path().join("none")), "");
    }

    #[tokio::test]
    async fn remove_dir_retrying_removes_and_tolerates_missing() {
        let dir = tempfile::tempdir().unwrap();
        let host = dir.path().join("host");
        std::fs::create_dir_all(host.join("bin")).unwrap();
        std::fs::write(host.join("driver.log"), "x").unwrap();
        super::remove_dir_retrying(&host).await.unwrap();
        assert!(!host.exists());
        // Already gone (removed by another step): not an error.
        super::remove_dir_retrying(&host).await.unwrap();
    }
}
