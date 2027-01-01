// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The relay: machines register over WebSocket with a relay token; clients
//! reach them at `/m/<machine-id>/…` (path mode, prefix stripped) or
//! `<machine-id>.<domain>` (host mode). Every client request becomes one
//! yamux stream carrying HTTP/1.1 (including WebSocket upgrades) or h2
//! (gRPC) to the machine's spacesd.
//!
//! Two registration modes share one relay:
//! - **Static relay tokens** (self-hosting): machines register with a
//!   shared secret and clients present the env token end to end; the relay
//!   forwards it unmodified and never stores it, but it does parse it in
//!   transit like every request it proxies (TLS terminates in front of the
//!   relay). See the crate README's "What the relay can see".
//! - **Accounts** (cua.ai): machines are registered by a signed-in user
//!   (`POST /v1/machines`) and join with the machine token they got back.
//!   Clients present their account token; the relay checks ownership /
//!   allowlist / sharing, strips the client's credentials and forwards a
//!   short-lived relay-signed principal assertion instead (see
//!   [`crate::assertion`]). The machine directory API lives in
//!   [`crate::api`].

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use axum::body::Body;
use axum::extract::ws::{close_code, CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri, Version};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use futures_util::io::{AsyncReadExt as _, AsyncWriteExt as _};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use tokio::sync::mpsc;
use tokio_util::compat::FuturesAsyncReadCompatExt as _;
use tokio_util::sync::CancellationToken;

use crate::assertion::{self, AssertionClaims, RelayKey, ASSERTION_HEADER};
use crate::auth_log::{self, Reason, Route};
use crate::client_socket::ClientSocket;
use crate::devices::{DevicePolicy, DeviceStore, DEVICE_SESSION_HEADER};
use crate::directory::{Directory, DirectoryError, MachineRecord, MACHINE_TOKEN_PREFIX};
use crate::erasure::SyncHold;
use crate::join_limit::{Share, Throttled};
use crate::meter::{Meter, MeterStream};
use crate::mux::{self, Counted, Counters, MuxHandle};
use crate::oidc::{Identity, OidcValidator};
use crate::process_memory::{InBudget, NoPlace, StreamBudget};
use crate::ws::WsIo;
use crate::{
    valid_machine_id, CONNECT_PATH, HEARTBEAT_BYTE, MACHINE_ID_HEADER, PHONE_SUPPORT_HEADER,
    VERSION_HEADER,
};

/// Header a client may use for its account token instead of
/// `authorization` (so an env token can travel in `authorization`).
pub const RELAY_AUTHORIZATION_HEADER: &str = "x-cua-relay-authorization";
/// How long a client stays in a machine's presence list after its last
/// stream closed.
const PRESENCE_LINGER: Duration = Duration::from_secs(30);

/// Default for [`RelayConfig::audit_retention_days`].
pub const DEFAULT_AUDIT_RETENTION_DAYS: u64 = 400;
/// Default for [`RelayConfig::mesh_endpoint_retention_days`].
pub const DEFAULT_MESH_ENDPOINT_RETENTION_DAYS: u64 = 7;

/// Exact browser origins allowed by `CUA_RELAY_CORS_ORIGINS`. Empty: none.
///
/// Wildcards (`*`), opaque `null` origins, userinfo, paths, queries and
/// fragments are rejected at parse time. `Access-Control-Allow-Credentials` is
/// never emitted (clients authenticate with headers, never cookies).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CorsOrigins(BTreeMap<String, HeaderValue>);

impl CorsOrigins {
    /// Parses a comma-separated list of exact `http://` or `https://` origins
    /// (empty entries are skipped).
    pub fn parse(list: &str) -> Result<Self, String> {
        let mut origins = BTreeMap::new();
        for raw in list.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let (canonical, value) = parse_cors_origin(raw)?;
            origins.insert(canonical, value);
        }
        Ok(Self(origins))
    }

    /// True when no origins are configured (CORS headers are not emitted).
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Number of configured origins.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether `origin` is an exact match for a configured origin.
    pub fn contains(&self, origin: &str) -> bool {
        self.0.contains_key(origin)
    }

    fn get(&self, origin: &str) -> Option<&HeaderValue> {
        self.0.get(origin)
    }
}

fn parse_cors_origin(raw: &str) -> Result<(String, HeaderValue), String> {
    if raw.contains('*') {
        return Err(format!(
            "`{raw}`: wildcards are not allowed; list exact origins"
        ));
    }
    if raw
        .bytes()
        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(format!(
            "`{raw}`: origin must not contain whitespace or control characters"
        ));
    }
    let (scheme, rest) = raw
        .split_once("://")
        .ok_or_else(|| format!("`{raw}`: origin must be an http:// or https:// URL"))?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(format!("`{raw}`: scheme must be `http` or `https`"));
    }
    if rest.is_empty() || rest.ends_with(':') || rest.contains(['/', '\\', '?', '#', '@']) {
        return Err(format!(
            "`{raw}`: origin must contain only scheme, host and optional port"
        ));
    }
    let parsed = url::Url::parse(raw).map_err(|e| format!("`{raw}`: invalid origin: {e}"))?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.host_str().is_none()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(format!(
            "`{raw}`: origin must contain only scheme, host and optional port"
        ));
    }
    let canonical = parsed.origin().ascii_serialization();
    if canonical == "null" {
        return Err(format!("`{raw}`: opaque origins are not allowed"));
    }
    let value = HeaderValue::from_str(&canonical)
        .map_err(|e| format!("`{raw}`: invalid header value: {e}"))?;
    Ok((canonical, value))
}

/// Relay configuration.
#[derive(Debug, Clone)]
pub struct RelayConfig {
    /// Accepted machine-registration tokens.
    pub tokens: Vec<String>,
    /// Maximum machines connected per registration token.
    pub max_machines_per_token: usize,
    /// Machine joins admitted per second once the burst is used; the rest are
    /// refused with 503 and a `Retry-After`. Each account and static token is
    /// also held to a share of it, sized to the machines it may have.
    /// 0: no limit. See [`crate::join_limit`].
    pub join_rate_per_sec: f64,
    /// Machine joins admitted at once.
    pub join_burst: u32,
    /// Maximum concurrent client streams per machine.
    pub max_streams_per_machine: u32,
    /// A machine without a heartbeat for this long is dropped.
    pub machine_idle_timeout: Duration,
    /// Host-mode domain: `<id>.<domain>` routes to machine `<id>`.
    pub host_domain: Option<String>,
    /// With a host domain, keep forwarding `/m/<id>/…` on the main origin
    /// (for clients that build path-mode URLs), except that a browser
    /// opening a path-mode share link is redirected to the share's own
    /// origin (see [`legacy_share_redirect`]). Off: a host domain turns
    /// path mode off (S6).
    pub keep_path_mode: bool,
    /// Public TCP shares (a port per share from a pool; see
    /// [`crate::tcp_shares`]). `None`: off.
    pub tcp_shares: Option<crate::tcp_shares::TcpShareConfig>,
    /// Token for `/relay/v1/machines`.
    pub admin_token: Option<String>,
    /// Refuse client requests that carry no spacesd credential
    /// (bearer header, ticket or signed URL). The relay cannot validate it;
    /// this only stops anonymous scanning from reaching machines.
    pub require_client_credentials: bool,
    /// Account mode: validates cua.ai account tokens. `None` disables the
    /// machine directory API and account machines.
    pub oidc: Option<Arc<OidcValidator>>,
    /// Where the machine directory is persisted (in memory when unset).
    pub state_file: Option<PathBuf>,
    /// Assertion signing key (a fresh one per process when unset).
    pub signing_key: Option<Arc<RelayKey>>,
    /// Public base URL (`https://relay.cua.ai`): assertion issuer and the
    /// machine URLs in the directory. Derived from `Host` when unset.
    pub public_url: Option<String>,
    /// Maximum machines one account may register.
    pub max_machines_per_account: usize,
    /// Account mode: client devices must be enrolled (with a second factor)
    /// to list or reach machines. See [`crate::devices`].
    pub device_enrollment: bool,
    /// Enrollment lifetime, migration grace period, bootstrap window and
    /// session lifetime.
    pub device_policy: DevicePolicy,
    /// Where devices and the audit log are persisted (default: next to the
    /// state file, `<state>.devices.json`; in memory without one).
    pub devices_file: Option<PathBuf>,
    /// Largest number of concurrent client streams across *every* machine
    /// at once (S7): a memory budget independent of how many machines are
    /// connected, enforced with backpressure (a new stream is refused, not
    /// buffered, once the budget is spent). Bytes are bounded per machine
    /// by `machine_window_bytes` × connected machines; this bounds them
    /// across all machines at once regardless of how many are connected, so
    /// one user's worth of machines and slow readers cannot, by itself,
    /// exhaust the pod and drop every other machine's connection with it.
    pub max_global_streams: u64,
    /// Clients' connections are probed once idle for this long, to notice one
    /// that is gone ([`crate::client_socket`]).
    pub client_keepalive: Duration,
    /// yamux's own per-machine-connection stream cap, the machine's own
    /// streams included: clients get at most [`mux::max_outbound`] of them,
    /// whatever `max_streams_per_machine` says. Must satisfy `machine_window_bytes >= machine_max_streams * 256 KiB`.
    pub machine_max_streams: usize,
    /// yamux's per-machine connection receive window: the most one
    /// machine's connection buffers across all of its streams (S7).
    pub machine_window_bytes: usize,
    /// The mesh coordinator and encrypted relay (see [`crate::mesh`]).
    pub mesh: crate::mesh::MeshConfig,
    /// Where the mesh registry persists (default: next to the state file,
    /// `<state>.mesh.json`; in memory without one).
    pub mesh_file: Option<PathBuf>,
    /// Hard cap on the bytes this relay forwards per UTC month, over the mesh
    /// and the tunnels together (0: unlimited). Needs `egress_file` or
    /// `state_file`. See [`crate::egress`].
    pub monthly_cap_bytes: u64,
    /// Where this month's count persists (default: next to the state file,
    /// `<state>.egress.json`).
    pub egress_file: Option<PathBuf>,
    /// The clock the months are read from (only tests advance it).
    pub egress_clock: crate::clock::Clock,
    /// Free-space reserve and per-account quota for pool writes (see
    /// [`crate::storage`]).
    pub storage_limits: crate::storage::StorageLimits,
    /// Allowance metering (account mode). Its usage file defaults to
    /// `<state>.usage.json` next to the state file.
    #[cfg(feature = "hosted")]
    pub meter: crate::meter::MeterConfig,
    /// Push notifications for the phone app (`None`: off, the routes
    /// answer 404). See [`crate::push_api`].
    pub push: Option<crate::push_api::PushConfig>,
    /// Where team access comes from (`teams.json`, shadow, organizations)
    /// and how the Spaces API is reached.
    #[cfg(feature = "hosted")]
    pub org_access: crate::org_access::OrgAccessConfig,
    /// For this long after start, a request for a known machine that is
    /// not connected waits for it to reconnect instead of failing: the
    /// machines of the relay this one took over from are on their way
    /// (CUA-1774). Zero: fail at once.
    pub reconnect_grace: Duration,
    /// On SIGTERM, how long to keep machine tunnels open for client
    /// streams still running before closing them (connection draining). New
    /// tunnels are refused for that time. Zero: close at once. Bounded by
    /// the shutdown grace in the binary.
    pub drain: Duration,
    /// The OIDC web client behind the browser sign-in of `cua share`
    /// links (see [`crate::share_web`]). `None`: no browser sign-in.
    pub share_web: Option<crate::share_web::ShareWebConfig>,
    /// Rate limits for anonymous requests to public share links.
    pub share_limits: crate::share_web::ShareLimits,
    /// Key file of the analytics ids and log tags ([`crate::ident`]).
    /// `None`: next to the state file, or in memory without one.
    pub analytics_key_file: Option<PathBuf>,
    /// Audit entries older than this many days are dropped (0: only the
    /// per-account count limit applies).
    pub audit_retention_days: u64,
    /// A mesh node offline for more than this many days loses its stored
    /// endpoints (its key registration stays). 0: never.
    pub mesh_endpoint_retention_days: u64,
    /// Reverse proxies whose `X-Forwarded-For` is believed. Empty: never,
    /// the socket peer is the client address.
    pub trusted_proxies: crate::proxies::TrustedProxies,
    /// Exact browser origins allowed for cross-origin API and Cua Live
    /// companion requests (`CUA_RELAY_CORS_ORIGINS`). Empty: no CORS headers
    /// are emitted.
    pub cors_origins: CorsOrigins,
}

impl RelayConfig {
    /// The file of the monthly traffic count, when there is one.
    pub fn egress_path(&self) -> Option<PathBuf> {
        crate::egress::count_file(self.egress_file.as_deref(), self.state_file.as_deref())
    }
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            tokens: Vec::new(),
            max_machines_per_token: 16,
            join_rate_per_sec: crate::join_limit::DEFAULT_JOIN_RATE_PER_SEC,
            join_burst: crate::join_limit::DEFAULT_JOIN_BURST,
            // Down from an earlier 1000 (S7): yamux's own per-connection
            // cap (machine_max_streams) is now the smaller crate::mux::
            // MAX_STREAMS, so this app-level check should not be looser than
            // it. `mux::max_outbound` refuses a little earlier.
            max_streams_per_machine: crate::mux::MAX_STREAMS as u32,
            machine_idle_timeout: Duration::from_secs(90),
            host_domain: None,
            keep_path_mode: false,
            tcp_shares: None,
            admin_token: None,
            require_client_credentials: true,
            oidc: None,
            state_file: None,
            signing_key: None,
            public_url: None,
            max_machines_per_account: 32,
            device_enrollment: true,
            device_policy: DevicePolicy::default(),
            devices_file: None,
            // 4096 streams: at a default 256 KiB yamux starting window this
            // is at most ~1 GiB actively buffered relay-wide even if every
            // stream's window grew to the per-machine ceiling at once,
            // comfortably inside a 1 GiB pod alongside the rest of the
            // process. Tune to the deployed pod's actual memory limit.
            max_global_streams: 4096,
            client_keepalive: crate::client_socket::KEEPALIVE,
            machine_max_streams: crate::mux::MAX_STREAMS,
            machine_window_bytes: crate::mux::DEFAULT_WINDOW_BYTES,
            mesh: crate::mesh::MeshConfig::default(),
            mesh_file: None,
            monthly_cap_bytes: 0,
            egress_file: None,
            egress_clock: crate::clock::Clock::default(),
            storage_limits: crate::storage::StorageLimits::default(),
            push: None,
            #[cfg(feature = "hosted")]
            meter: crate::meter::MeterConfig::default(),
            #[cfg(feature = "hosted")]
            org_access: crate::org_access::OrgAccessConfig::default(),
            reconnect_grace: Duration::ZERO,
            drain: Duration::ZERO,
            share_web: None,
            share_limits: crate::share_web::ShareLimits::default(),
            analytics_key_file: None,
            audit_retention_days: DEFAULT_AUDIT_RETENTION_DAYS,
            mesh_endpoint_retention_days: DEFAULT_MESH_ENDPOINT_RETENTION_DAYS,
            trusted_proxies: crate::proxies::TrustedProxies::default(),
            cors_origins: CorsOrigins::default(),
        }
    }
}

/// Who registered a connected machine.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Registrant {
    /// A static relay token (its index).
    Static(usize),
    /// A machine token from the account directory; the owning account.
    Account(String),
}

/// The registrant name of `account` in the mesh registry
/// ([`Relay::registrant_name`]).
pub(crate) fn account_registrant(account: &str) -> String {
    format!("account:{account}")
}

/// The registrant name of a static relay token.
fn static_registrant(token: &str) -> String {
    format!("static:{}", crate::ident::static_token_tag(token))
}

/// The credential a machine joins with.
struct JoinCredential {
    registrant: Registrant,
    /// Hash of the machine token, for [`Registrant::Account`].
    token_sha256: Option<String>,
}

/// Why a machine may not join.
struct JoinRefusal {
    status: StatusCode,
    message: &'static str,
}

impl JoinRefusal {
    const DRAINING: Self = Self::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "the relay is restarting; reconnect",
    );

    const fn new(status: StatusCode, message: &'static str) -> Self {
        Self { status, message }
    }

    /// Tells a computer that is already upgraded, with a close frame.
    async fn close(self, mut socket: WebSocket) {
        let code = match self.status {
            StatusCode::SERVICE_UNAVAILABLE => close_code::RESTART,
            StatusCode::TOO_MANY_REQUESTS => close_code::AGAIN,
            _ => close_code::POLICY,
        };
        let frame = Message::Close(Some(CloseFrame {
            code,
            reason: self.message.into(),
        }));
        // A peer that does not read is dropped.
        let _ = tokio::time::timeout(Duration::from_secs(5), socket.send(frame)).await;
    }
}

/// One client (account user) using a machine.
#[derive(Debug, Clone)]
pub(crate) struct ClientPresence {
    pub email: Option<String>,
    pub name: Option<String>,
    pub streams: u32,
    pub since: u64,
    pub last_seen: Instant,
}

/// Prefix of the cut-token key of a user's phone streams.
const PHONE_CUT_PREFIX: &str = "phone:";

pub(crate) struct Machine {
    pub(crate) id: String,
    pub(crate) registrant: Registrant,
    /// Hash of the machine token it joined with, for [`Registrant::Account`].
    token_sha256: Option<String>,
    pub(crate) version: String,
    /// The machine said it serves phones (`PHONE_SUPPORT_HEADER`).
    pub(crate) phone_support: bool,
    pub(crate) connected_at: SystemTime,
    generation: u64,
    handle: MuxHandle,
    counters: Arc<Counters>,
    active: AtomicU32,
    last_heartbeat: Mutex<Instant>,
    pub(crate) abort: tokio::task::AbortHandle,
    /// Cancelled to cut every client stream ("stop sharing").
    clients_cut: Mutex<CancellationToken>,
    /// Per-account children of `clients_cut`: cancelled to cut one
    /// account's streams (its access was revoked) and no one else's.
    user_cuts: Mutex<HashMap<String, CancellationToken>>,
    /// Account users with open (or recently closed) streams.
    pub(crate) clients: Mutex<HashMap<String, ClientPresence>>,
}

impl Machine {
    /// Time since the machine's last heartbeat.
    pub(crate) fn heartbeat_age(&self) -> Duration {
        self.last_heartbeat.lock().expect("heartbeat").elapsed()
    }

    /// Cuts every client stream and forgets presence.
    pub(crate) fn cut_clients(&self) {
        // Same lock order as `cut_token`, held across both, so no stream
        // can attach a per-account token to the old one in between.
        let old = {
            let mut all = self.clients_cut.lock().expect("cut");
            self.user_cuts.lock().expect("user cuts").clear();
            std::mem::take(&mut *all)
        };
        old.cancel();
        self.clients.lock().expect("clients").clear();
    }

    /// Cuts the streams of account user `user` (including its phones) only,
    /// and drops it from presence (CUA-1417: a revoke must not cut anyone else).
    pub(crate) fn cut_user(&self, user: &str) {
        let phone_key = format!("{PHONE_CUT_PREFIX}{user}");
        let (user_token, phone_token) = {
            let mut cuts = self.user_cuts.lock().expect("user cuts");
            (cuts.remove(user), cuts.remove(&phone_key))
        };
        if let Some(token) = user_token {
            token.cancel();
        }
        if let Some(token) = phone_token {
            token.cancel();
        }
        self.clients.lock().expect("clients").remove(user);
    }

    /// Cuts the streams of `user`'s phones only.
    pub(crate) fn cut_phones_of(&self, user: &str) {
        let key = format!("{PHONE_CUT_PREFIX}{user}");
        if let Some(token) = self.user_cuts.lock().expect("user cuts").remove(&key) {
            token.cancel();
        }
    }

    /// The token a new stream watches: its account's own (a child of the
    /// machine-wide one), or the machine-wide one when it is not attributed.
    fn cut_token(&self, user: Option<&str>, phone: bool) -> CancellationToken {
        let all = self.clients_cut.lock().expect("cut");
        let Some(user) = user else {
            return all.clone();
        };
        let mut cuts = self.user_cuts.lock().expect("user cuts");
        let account = cuts
            .entry(user.to_owned())
            .or_insert_with(|| all.child_token())
            .clone();
        if !phone {
            return account;
        }
        // A phone's streams hang from a child of the account's token, so they
        // can be cut without the account's computers' streams while cutting
        // the account terminates both.
        cuts.entry(format!("{PHONE_CUT_PREFIX}{user}"))
            .or_insert_with(|| account.child_token())
            .clone()
    }

    fn client_enter(&self, who: &Identity) {
        let mut clients = self.clients.lock().expect("clients");
        let entry = clients
            .entry(who.user.clone())
            .or_insert_with(|| ClientPresence {
                email: who.email.clone(),
                name: who.name.clone(),
                streams: 0,
                since: assertion::now_secs(),
                last_seen: Instant::now(),
            });
        entry.streams += 1;
        entry.last_seen = Instant::now();
    }

    fn client_leave(&self, user: &str) {
        if let Some(entry) = self.clients.lock().expect("clients").get_mut(user) {
            entry.streams = entry.streams.saturating_sub(1);
            entry.last_seen = Instant::now();
        }
    }

    /// Forgets that `user` used this machine: nothing is metered as them any
    /// more.
    #[cfg(feature = "hosted")]
    pub(crate) fn forget_client(&self, user: &str) {
        self.clients.lock().expect("clients").remove(user);
    }

    /// The account user who most recently used this machine (within the
    /// presence linger): who a machine-minted ticket (a viewer's media
    /// WebSocket) most likely belongs to, for metering only.
    fn recent_client(&self) -> Option<Identity> {
        let clients = self.clients.lock().expect("clients");
        clients
            .iter()
            .filter(|(_, c)| c.streams > 0 || c.last_seen.elapsed() < PRESENCE_LINGER)
            .max_by_key(|(_, c)| c.last_seen)
            .map(|(user, c)| Identity {
                user: user.clone(),
                account: user.clone(),
                email: c.email.clone(),
                name: c.name.clone(),
                auth_time: None,
                issued_at: None,
                mfa: false,
                azp: None,
                orgs: Vec::new(),
            })
    }

    /// Clients with open streams or a stream closed within the linger.
    pub(crate) fn presence(&self) -> Vec<(String, ClientPresence)> {
        let mut clients = self.clients.lock().expect("clients");
        clients.retain(|_, c| c.streams > 0 || c.last_seen.elapsed() < PRESENCE_LINGER);
        let mut rows: Vec<_> = clients
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        rows
    }
}

/// Relay state.
#[derive(Clone)]
pub struct Relay {
    pub(crate) config: Arc<RelayConfig>,
    /// The connected machines. Lock order: `machines`, then the mesh's tables,
    /// then the directory's records (see [`crate::mesh`] for the whole
    /// order). The directory never calls out while it holds its lock.
    pub(crate) machines: Arc<Mutex<HashMap<String, Arc<Machine>>>>,
    generation: Arc<AtomicU64>,
    pub(crate) directory: Arc<Directory>,
    pub(crate) devices: Arc<DeviceStore>,
    pub(crate) teams: Arc<crate::teams::Teams>,
    /// Team access from Keycloak Organizations and the Spaces API.
    pub(crate) org: Arc<crate::org_access::OrgAccess>,
    /// Plans from the Spaces API's entitlements, when that is the source.
    #[cfg(feature = "hosted")]
    pub(crate) plans: Option<crate::plan_source::EntitlementPlans>,
    /// Accounts being erased, and the requests that hold accounts.
    pub(crate) erasures: Arc<crate::erasure::Erasures>,
    /// Who reached each machine, and whose access was revoked (tickets).
    pub(crate) grants: Arc<crate::grants::Grants>,
    /// Pairing codes ("add a machine" by link or QR).
    pub(crate) pairing: Arc<crate::pairing::PairingStore>,
    /// Each account's default Space and fallback order.
    pub(crate) spaces: Arc<crate::spaces::SpacesSettings>,
    /// Removed computers' Spaces still to delete on them.
    pub(crate) pending_deletions: Arc<crate::pending_deletions::PendingDeletions>,
    pub(crate) key: Arc<RelayKey>,
    /// Open client streams across every machine (S7): the global memory
    /// budget.
    pub(crate) streams: Arc<StreamBudget>,
    /// Client streams refused at the global budget since start.
    pub(crate) streams_refused: Arc<AtomicU64>,
    /// The mesh coordinator's registry and connections.
    pub(crate) mesh: Arc<crate::mesh::MeshState>,
    /// The monthly cap on everything the relay forwards.
    pub(crate) budget: Arc<crate::egress::Budget>,
    /// Each account's pool: coordinator lease, job log, mailbox.
    pub(crate) pool: Arc<crate::pool::PoolState>,
    /// The state volume's health (write failures, budget, probe).
    pub(crate) storage: Arc<crate::storage::Storage>,
    /// Allowance metering.
    pub(crate) meter: Arc<Meter>,
    /// Connection outcome counters (`cua_relay_connections_total`).
    pub(crate) conns: Arc<crate::conn_metrics::ConnMetrics>,
    /// Admission control for machine joins (a reconnect storm after a restart).
    join_admission: Arc<Mutex<crate::join_limit::JoinAdmission<Registrant>>>,
    /// When this relay started (the reconnect grace counts from it).
    started: Instant,
    /// Set on SIGTERM: no new machine tunnels or mesh connections.
    draining: Arc<std::sync::atomic::AtomicBool>,
    /// Share links: browser sign-in state and public-link rate limits.
    pub(crate) share: Arc<crate::share_web::ShareState>,
    /// Public TCP shares, when configured.
    pub(crate) tcp: Option<Arc<crate::tcp_shares::TcpShares>>,
}

/// What [`Relay::drain`] did.
#[derive(Debug, Clone, Copy)]
pub struct DrainReport {
    /// Machine tunnels open when the drain began.
    pub machines: usize,
    /// Mesh connections open when the drain began.
    pub mesh: usize,
    /// Client streams open when the drain began.
    pub streams_at_start: u64,
    /// Client streams still open when the tunnels were closed (cut).
    pub streams_left: u64,
    /// How long the relay waited for the streams.
    pub waited: Duration,
}

impl DrainReport {
    fn log(&self) {
        tracing::info!(
            machines = self.machines,
            mesh = self.mesh,
            streams_at_start = self.streams_at_start,
            streams_cut = self.streams_left,
            waited_ms = self.waited.as_millis() as u64,
            "drained: closed machine and mesh connections"
        );
    }
}

/// One row of `/relay/v1/machines`.
#[derive(Debug, Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct MachineStatus {
    /// Machine id.
    pub id: String,
    /// Reported spacesd version.
    pub version: String,
    /// Seconds since the Unix epoch.
    pub connected_at: u64,
    /// Open client streams.
    pub active_streams: u32,
    /// Bytes from clients to the machine.
    pub bytes_to_machine: u64,
    /// Bytes from the machine to clients.
    pub bytes_from_machine: u64,
}

impl Relay {
    /// The kinds of the account's audit log, oldest first (for tests and
    /// diagnostics: the HTTP log needs device enrollment and a session).
    #[doc(hidden)]
    pub fn audit_kinds(&self, account: &str) -> Vec<String> {
        self.devices
            .audit_log(account, usize::MAX)
            .into_iter()
            .map(|e| e.event.kind)
            .collect()
    }

    /// Creates a relay. Panics if the configured state file is unreadable;
    /// use [`Relay::try_new`] to handle that.
    pub fn new(config: RelayConfig) -> Self {
        Self::try_new(config).expect("relay state file")
    }

    /// Creates a relay, loading the machine directory from the state file.
    /// Temp files interrupted writes left in the state directory are
    /// removed first (one relay per state directory).
    pub fn try_new(config: RelayConfig) -> std::io::Result<Self> {
        let devices_file = config.devices_file.clone().or_else(|| {
            config
                .state_file
                .as_ref()
                .map(|p| p.with_extension("devices.json"))
        });
        let state_dir = config
            .state_file
            .as_ref()
            .or(devices_file.as_ref())
            .or(config.egress_file.as_ref())
            .map(|p| crate::handover::dir_of(p));
        if let Some(dir) = &state_dir {
            std::fs::create_dir_all(dir)?;
        }
        // The analytics id / log tag key, before anything can log a tag.
        let ident_path = config.analytics_key_file.clone().or_else(|| {
            crate::ident::default_path(
                config.state_file.as_deref(),
                devices_file.as_deref(),
                config.mesh_file.as_deref(),
            )
        });
        crate::ident::install(ident_path.as_deref())?;
        let storage = Arc::new(crate::storage::Storage::new(
            state_dir.clone(),
            config.storage_limits,
        ));
        if let Some(dir) = &state_dir {
            // The pools sweep their own directories when they open.
            let (files, bytes) = crate::storage::sweep_temps(dir, 0)?;
            storage.temps_removed(files, bytes);
        }
        let directory = match &config.state_file {
            Some(path) => Directory::open_with(
                path.clone(),
                config.max_machines_per_account,
                storage.clone(),
            )?,
            None => Directory::in_memory(config.max_machines_per_account),
        };
        let devices = match devices_file {
            Some(path) => DeviceStore::open_with(path, config.device_policy, storage.clone())?,
            None => DeviceStore::in_memory(config.device_policy),
        };
        let grants = match &config.state_file {
            Some(path) => crate::grants::Grants::open_with(
                path.with_extension("grants.json"),
                storage.clone(),
            )?,
            None => crate::grants::Grants::in_memory(),
        };
        let pairing = match &config.state_file {
            Some(path) => crate::pairing::PairingStore::open_with(
                path.with_extension("pairing.json"),
                storage.clone(),
            )?,
            None => crate::pairing::PairingStore::in_memory(),
        };
        let spaces = match &config.state_file {
            Some(path) => crate::spaces::SpacesSettings::open_with(
                path.with_extension("spaces.json"),
                storage.clone(),
            )?,
            None => crate::spaces::SpacesSettings::in_memory(),
        };
        let pending_deletions = match &config.state_file {
            Some(path) => crate::pending_deletions::PendingDeletions::open_with(
                path.with_extension("pending-deletions.json"),
                storage.clone(),
            )?,
            None => crate::pending_deletions::PendingDeletions::in_memory(),
        };
        let key = config
            .signing_key
            .clone()
            .unwrap_or_else(|| Arc::new(RelayKey::generate()));
        let mesh_file = config.mesh_file.clone().or_else(|| {
            config
                .state_file
                .as_ref()
                .map(|p| p.with_extension("mesh.json"))
        });
        let mesh = Arc::new(crate::mesh::MeshState::open_with(
            mesh_file,
            storage.clone(),
        )?);
        let budget = Arc::new(crate::egress::Budget::open(
            config.egress_path(),
            config.monthly_cap_bytes,
            config.egress_clock.clone(),
            storage.clone(),
        )?);
        let pool = Arc::new(crate::pool::PoolState::open_with(
            config.state_file.as_ref().map(|p| p.with_extension("pool")),
            storage.clone(),
        )?);
        #[cfg(feature = "hosted")]
        let crate::hosted::HostedState {
            meter,
            teams,
            org,
            plans,
        } = crate::hosted::open(&config, &storage)?;
        #[cfg(not(feature = "hosted"))]
        let (meter, teams, org) = crate::free::open();
        let tcp = match &config.tcp_shares {
            Some(cfg) => Some(Arc::new(crate::tcp_shares::TcpShares::open(
                cfg.clone(),
                config
                    .state_file
                    .as_ref()
                    .map(|p| p.with_extension("tcp.json")),
            )?)),
            None => None,
        };
        let join_admission = Arc::new(Mutex::new(crate::join_limit::JoinAdmission::new(
            config.join_rate_per_sec,
            config.join_burst,
            Instant::now(),
        )));
        let streams = Arc::new(StreamBudget::new(config.max_global_streams));
        let relay = Self {
            config: Arc::new(config),
            machines: Arc::default(),
            generation: Arc::default(),
            directory: Arc::new(directory),
            devices: Arc::new(devices),
            teams,
            org,
            #[cfg(feature = "hosted")]
            plans,
            erasures: Arc::default(),
            grants: Arc::new(grants),
            pairing: Arc::new(pairing),
            spaces: Arc::new(spaces),
            pending_deletions: Arc::new(pending_deletions),
            key,
            streams,
            streams_refused: Arc::default(),
            mesh,
            budget,
            pool,
            storage,
            meter,
            conns: Arc::default(),
            join_admission,
            started: Instant::now(),
            draining: Arc::default(),
            share: Arc::default(),
            tcp,
        };
        relay.sweep_retention();
        Ok(relay)
    }

    /// Drops what has outlived its retention: audit entries older than
    /// `audit_retention_days`, stored mesh endpoints of nodes offline longer
    /// than `mesh_endpoint_retention_days`. At start and then hourly.
    pub fn sweep_retention(&self) {
        let audit = self.devices.trim_audit(self.config.audit_retention_days);
        let endpoints = self
            .mesh
            .forget_stale_endpoints(self.config.mesh_endpoint_retention_days);
        #[cfg(feature = "hosted")]
        let audit = audit + self.teams.trim_audit(self.config.audit_retention_days);
        if audit + endpoints > 0 {
            tracing::info!(audit, endpoints, "retention sweep dropped expired data");
        }
    }

    /// The HTTP router.
    pub fn router(&self) -> Router {
        let json_api = Router::new()
            .merge(crate::api::routes())
            .merge(crate::device_api::routes())
            .merge(crate::push_api::routes())
            .merge(crate::pool::routes())
            .merge(crate::meter::routes())
            .merge(self.hosted_routes())
            .merge(crate::pairing::routes())
            .merge(crate::spaces::routes())
            .merge(crate::pending_deletions::routes())
            .merge(crate::tcp_shares::routes())
            .layer(axum::middleware::from_fn(json_api_errors));
        Router::new()
            // Liveness: the process answers. Never touches the disk.
            .route("/healthz", get(crate::route_marker::healthz))
            // The state volume: a write probe, free space, each store's
            // last write (503 when the probe or a store fails).
            .route("/readyz", get(readyz))
            .route("/metrics", get(metrics))
            .route(CONNECT_PATH, get(machine_connect))
            .route(cua_mesh::proto::CONNECT_PATH, get(crate::mesh::connect))
            .route("/relay/v1/machines", get(machine_list))
            .route("/relay/v1/mesh", get(mesh_status))
            .merge(json_api)
            .merge(if self.share_web_enabled() {
                crate::share_web::routes()
            } else {
                Router::new()
            })
            // Every route above; `proxy` has its own scope. Outside one no
            // account credential is good.
            .route_layer(axum::middleware::from_fn_with_state(
                self.clone(),
                erasure_scope,
            ))
            .fallback(proxy)
            .layer(axum::middleware::from_fn_with_state(self.clone(), cors))
            .layer(axum::middleware::from_fn_with_state(
                self.clone(),
                share_hosts,
            ))
            // Outside every route, share origins too: what a connected chat may ask.
            .layer(axum::middleware::from_fn(crate::connector::confine))
            .layer(axum::middleware::from_fn_with_state(
                self.clone(),
                count_connections,
            ))
            .layer(axum::middleware::from_fn(security_headers))
            // Before everything that asks which host a request is for.
            .layer(axum::middleware::map_request(host_from_target))
            .with_state(self.clone())
    }

    /// The hosted relay's Teams and internal routes. Without the
    /// `hosted` feature the Teams routes answer 410: not on this relay.
    fn hosted_routes(&self) -> Router<Relay> {
        #[cfg(feature = "hosted")]
        return crate::hosted::routes(self);
        #[cfg(not(feature = "hosted"))]
        return crate::free::routes();
    }

    /// The mesh coordinator (registry, connections, counters).
    pub fn mesh(&self) -> &Arc<crate::mesh::MeshState> {
        &self.mesh
    }

    /// The monthly traffic budget.
    pub fn budget(&self) -> &Arc<crate::egress::Budget> {
        &self.budget
    }

    /// The relay's allowance meter.
    pub fn meter(&self) -> &Arc<Meter> {
        &self.meter
    }

    /// The relay's assertion signing key.
    pub fn signing_key(&self) -> &RelayKey {
        &self.key
    }

    /// The caller's role on `record`: its own (owner, allowlist, viewers)
    /// first, else an editor's through the teams it is in that the machine
    /// is shared with (their ids; empty for a direct role).
    pub(crate) fn machine_role(
        &self,
        record: &crate::directory::MachineRecord,
        who: &crate::oidc::Identity,
    ) -> Option<(crate::directory::Role, Vec<String>)> {
        if let Some(role) = record.role_of(who) {
            // Team-only sharing: a direct share counts only while the
            // owner's team still has the person (from the answers cached
            // when they opened it; nothing cached leaves it as it is).
            let outside = role != crate::directory::Role::Owner
                && self.org.team_only_sharing()
                && self
                    .org
                    .cached_share_allowed(&record.owner.id, &crate::team_sharing::who_keys(who))
                    == Some(false);
            if !outside {
                return Some((role, Vec::new()));
            }
        }
        let teams: Vec<String> = if self.org.source() == crate::org_access::TeamsSource::Org {
            // Organizations: what the Spaces API last answered (asked on
            // every open; dropped by a membership push), only while the
            // record's owner is a member of the same org.
            let orgs = self
                .org
                .cached_org_roles(&who.user, &record.owner.id, &record.id);
            // A team share can be watch only; one editor team is enough
            // to edit.
            if !orgs.is_empty() && orgs.iter().all(|(_, viewer)| *viewer) {
                return Some((
                    crate::directory::Role::Viewer,
                    orgs.into_iter().map(|(o, _)| o).collect(),
                ));
            }
            orgs.into_iter().map(|(o, _)| o).collect()
        } else {
            self.teams
                .access(record, None, &who.account)
                .into_iter()
                .map(|(t, _)| t)
                .collect()
        };
        (!teams.is_empty()).then_some((crate::directory::Role::Shared, teams))
    }

    /// Re-checks every account recently authorized on `machines` (all of
    /// them when `None`) after a sharing or team change, and revokes only
    /// the ones that lost access or dropped to a lower role: their streams
    /// are cut and their outstanding tickets refused. Everyone else,
    /// including the owner, keeps their sessions (CUA-1416, CUA-1417).
    pub(crate) fn reauthorize(&self, machines: Option<&[String]>) {
        use crate::grants::rank;
        let at = self.grants.revoke_stamp();
        let ids = match machines {
            Some(ids) => ids.to_vec(),
            None => {
                let mut ids = self.grants.machines();
                ids.extend(self.machine_ids());
                ids.sort();
                ids.dedup();
                ids
            }
        };
        for id in ids {
            let record = self.directory.get(&id);
            let role_of = |who: &Identity| {
                record
                    .as_ref()
                    .and_then(|r| self.machine_role(r, who))
                    .map(|(role, _)| rank(role))
            };
            let seen = self.grants.seen_on(&id);
            for (user, s) in &seen {
                let now = role_of(&s.identity(user));
                match now {
                    Some(n) if n == s.role => {}
                    // Raised (a viewer made an editor): reconnect to get
                    // sessions opened with the new role.
                    Some(n) if n > s.role => {
                        self.grants.set_role(&id, user, n);
                        if let Some(m) = self.machine(&id) {
                            m.cut_user(user);
                        }
                    }
                    _ => self.revoke_user(&id, user, s.role, now, at),
                }
            }
            // Live clients the store does not know (pruned): check them too.
            let Some(machine) = self.machine(&id) else {
                continue;
            };
            for (user, c) in machine.presence() {
                if seen.iter().any(|(u, _)| u == &user) {
                    continue;
                }
                let who = Identity {
                    user: user.clone(),
                    account: user.clone(),
                    email: c.email,
                    name: c.name,
                    auth_time: None,
                    issued_at: None,
                    mfa: false,
                    azp: None,
                    orgs: Vec::new(),
                };
                if role_of(&who).is_none() {
                    self.revoke_user(&id, &user, rank(crate::directory::Role::Shared), None, at);
                }
            }
        }
    }

    /// Revokes account user `user` on machine `id` (it had role rank
    /// `before`, now `now`): cuts its streams and refuses its older tickets.
    pub(crate) fn revoke_user(
        &self,
        id: &str,
        user: &str,
        before: u8,
        now: Option<u8>,
        at: crate::grants::Stamp,
    ) {
        self.grants.revoke(id, user, before, now, at);
        if let Some(m) = self.machine(id) {
            m.cut_user(user);
        }
        tracing::info!(machine = %id, user = %crate::ident::tag(user), "access revoked; the account's streams cut");
    }

    /// Cuts every stream and outstanding ticket of the account `account`
    /// on `machines` (all when `None`) without changing its access: a
    /// device of it was revoked or denied, and tickets don't say which
    /// device they were minted for.
    /// Cuts the streams of `user`'s phones on every machine (their computers' streams stay).
    pub(crate) fn cut_phones(&self, user: &str) {
        for machine in self.machines.lock().expect("machines").values() {
            machine.cut_phones_of(user);
        }
    }

    pub(crate) fn cut_account(&self, account: &str, machines: Option<&[String]>) {
        let at = self.grants.revoke_stamp();
        let ids = match machines {
            Some(ids) => ids.to_vec(),
            None => self.grants.machines(),
        };
        for id in ids {
            for (user, s) in self.grants.seen_on(&id) {
                if s.account == account || user == account {
                    self.revoke_user(&id, &user, s.role, Some(s.role), at);
                }
            }
        }
        for machine in self.machines.lock().expect("machines").values() {
            if machines.is_none_or(|m| m.contains(&machine.id)) {
                machine.cut_user(account);
            }
        }
    }

    /// Whether a machine-minted ticket may still be used: refused when it
    /// may predate a revoke of the account it was minted for.
    fn ticket_allowed(
        &self,
        id: &str,
        record: &crate::directory::MachineRecord,
        ticket: &crate::grants::TicketInfo,
    ) -> bool {
        use crate::grants::rank;
        // A ticket dies with the device whose call minted it: a revoked, lost
        // or expired device (a stolen phone) takes its tickets with it, and a
        // phone's ticket is refused whenever phone support is off (including
        // when push is disabled). Machines that predate device binding mint none.
        if let Some(device) = &ticket.device {
            if !self.devices.is_enrolled(device)
                || (!self.config.push.as_ref().is_some_and(|p| p.phones())
                    && self.devices.is_phone(device))
            {
                return false;
            }
        }
        if ticket.user.is_empty() {
            return true;
        }
        // An account deleted since the ticket was minted, or being deleted
        // (CUA-1950).
        if self.admit_ticket(ticket).is_err() {
            return false;
        }
        let (seen, mark) = self.grants.lookup(id, &ticket.user);
        let Some(s) = seen else {
            return crate::grants::ticket_allowed(ticket, None, mark, None);
        };
        let now = self
            .machine_role(record, &s.identity(&ticket.user))
            .map(|(role, _)| rank(role));
        if now.is_none_or(|n| n < s.role) {
            // A change the relay hasn't acted on yet: act on it now.
            self.revoke_user(id, &ticket.user, s.role, now, self.grants.revoke_stamp());
            return false;
        }
        crate::grants::ticket_allowed(ticket, Some(&s), mark, now)
    }

    /// Whether a file link signed for `link`'s account may still be used:
    /// [`Self::ticket_allowed`], and the relay must know the account on this
    /// machine. One it never let in (it may have come over the mesh) has no
    /// revoke mark to find, so only a role it has by its id alone counts.
    fn link_allowed(
        &self,
        id: &str,
        record: &crate::directory::MachineRecord,
        link: &crate::grants::TicketInfo,
    ) -> bool {
        if !self.ticket_allowed(id, record, link) {
            return false;
        }
        if link.user.is_empty() || self.grants.lookup(id, &link.user).0.is_some() {
            return true;
        }
        let who = Identity {
            user: link.user.clone(),
            account: link.user.clone(),
            email: None,
            name: None,
            auth_time: None,
            issued_at: None,
            mfa: false,
            azp: None,
            orgs: Vec::new(),
        };
        self.machine_role(record, &who)
            .is_some_and(|(role, _)| role != crate::directory::Role::Viewer)
    }

    /// The public base URL for a request (config, else `Host`).
    pub(crate) fn public_url(&self, headers: &HeaderMap) -> String {
        if let Some(url) = &self.config.public_url {
            return url.trim_end_matches('/').to_owned();
        }
        let host = headers
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("localhost");
        let proto = headers
            .get("x-forwarded-proto")
            .and_then(|h| h.to_str().ok())
            .filter(|p| *p == "https" || *p == "http")
            .unwrap_or("http");
        format!("{proto}://{host}")
    }

    /// The client URL for machine `id`: its own subdomain when a host-mode
    /// domain is configured (S6: a separate origin per machine), else the
    /// shared origin's `/m/<id>` path.
    pub(crate) fn machine_url(&self, headers: &HeaderMap, id: &str) -> String {
        let Some(domain) = &self.config.host_domain else {
            return format!("{}/m/{id}", self.public_url(headers));
        };
        let scheme = self
            .config
            .public_url
            .as_deref()
            .and_then(|u| u.split_once("://"))
            .map(|(s, _)| s.to_owned())
            .unwrap_or_else(|| {
                let https = headers
                    .get("x-forwarded-proto")
                    .and_then(|h| h.to_str().ok())
                    == Some("https");
                if https { "https" } else { "http" }.to_owned()
            });
        format!("{scheme}://{id}.{domain}")
    }

    /// The connected machine `id`, if any.
    pub(crate) fn machine(&self, id: &str) -> Option<Arc<Machine>> {
        self.machines.lock().expect("machines").get(id).cloned()
    }

    /// Within the reconnect grace after start, waits for the known machine
    /// `id` to connect (it was connected to the relay this one replaced and
    /// is reconnecting); `None` once the grace is over or for an unknown id.
    pub(crate) async fn await_reconnect(&self, id: &str) -> Option<Arc<Machine>> {
        let until = self.started + self.config.reconnect_grace;
        if Instant::now() >= until || self.directory.get(id).is_none() {
            return None;
        }
        while Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if let Some(machine) = self.machine(id) {
                return Some(machine);
            }
        }
        None
    }

    /// Whether `id` may join with `credential`, given the connected
    /// `machines`. The answer holds only while the caller keeps that lock:
    /// whoever revokes a credential changes the directory first and then
    /// drops the session under the same lock, so a join either sees the
    /// change here or is dropped by it.
    fn check_join(
        &self,
        machines: &HashMap<String, Arc<Machine>>,
        id: &str,
        credential: &JoinCredential,
    ) -> Result<(), JoinRefusal> {
        // The request that presented the token is over once the socket is
        // upgraded, so an erasure does not end it.
        if let Registrant::Account(owner) = &credential.registrant {
            if self.erasures.is_erasing(owner) {
                return Err(JoinRefusal::new(
                    StatusCode::UNAUTHORIZED,
                    crate::erasure::ERASED,
                ));
            }
        }
        let record = self.directory.get(id);
        match (&credential.registrant, record) {
            (Registrant::Static(_), Some(_)) => {
                return Err(JoinRefusal::new(
                    StatusCode::CONFLICT,
                    "computer id is registered to an account",
                ));
            }
            (Registrant::Static(_), None) => {}
            (Registrant::Account(owner), Some(record))
                if record.owner.id == *owner
                    && credential.token_sha256.as_ref() == Some(&record.token_sha256) =>
            {
                if self.directory.is_detached(&record) {
                    return Err(JoinRefusal::new(
                        StatusCode::FORBIDDEN,
                        crate::api::DETACHED_MESSAGE,
                    ));
                }
            }
            // Removed, rotated or registered again since it was presented.
            (Registrant::Account(_), _) => {
                return Err(JoinRefusal::new(
                    StatusCode::UNAUTHORIZED,
                    "invalid relay token",
                ));
            }
        }
        // The mesh matters to a static token only: an id with a record is
        // never a static machine's there.
        let static_name = matches!(credential.registrant, Registrant::Static(_))
            .then(|| self.registrant_name(&credential.registrant));
        if machines
            .get(id)
            .is_some_and(|m| m.registrant != credential.registrant)
            || static_name
                .as_deref()
                .is_some_and(|name| self.mesh.claimed_by_other(self, id, name))
        {
            return Err(JoinRefusal::new(
                StatusCode::CONFLICT,
                "computer id registered with another token",
            ));
        }
        if let Some(name) = static_name {
            // Every computer the token has connected, by tunnel or mesh,
            // counts once. A session under `id` is this registrant's own
            // (checked above) and the join replaces it, so it does not count.
            let mut ids = self.mesh.connected_ids(&name);
            ids.extend(
                machines
                    .values()
                    .filter(|m| m.registrant == credential.registrant)
                    .map(|m| m.id.clone()),
            );
            ids.remove(id);
            if ids.len() >= self.config.max_machines_per_token {
                return Err(JoinRefusal::new(
                    StatusCode::TOO_MANY_REQUESTS,
                    "computer limit for this token reached",
                ));
            }
        }
        Ok(())
    }

    /// Holds `who`, the [`Machine::recent_client`] a stream without an account
    /// is metered as, until it is. `None` when they are being erased, or were
    /// since `machine` named them.
    fn hold_recent_client(&self, machine: &Machine, who: &Identity) -> Option<SyncHold<'_>> {
        let hold = self.erasures.try_hold_sync(&[&who.account, &who.user])?;
        machine
            .clients
            .lock()
            .expect("clients")
            .contains_key(&who.user)
            .then_some(hold)
    }

    /// How the mesh registry names `registrant`. A static token goes by a
    /// keyed tag, not its place in the configuration: the registry outlives
    /// the process, and the next one may be given other tokens.
    pub(crate) fn registrant_name(&self, registrant: &Registrant) -> String {
        match registrant {
            Registrant::Static(index) => static_registrant(&self.config.tokens[*index]),
            Registrant::Account(owner) => account_registrant(owner),
        }
    }

    /// Whether `name` is the registrant name of a static token this relay
    /// accepts.
    pub(crate) fn is_static_registrant(&self, name: &str) -> bool {
        self.config
            .tokens
            .iter()
            .any(|token| static_registrant(token) == name)
    }

    /// Whether machine `id` is connected with a static relay token, by tunnel
    /// or mesh.
    pub(crate) fn static_connected(&self, id: &str) -> bool {
        self.machine(id)
            .is_some_and(|m| matches!(m.registrant, Registrant::Static(_)))
            || self.mesh.static_connected(id)
    }

    /// Registers `id` in the directory ([`Directory::register`]) unless it is
    /// connected with a static relay token. Both are decided under the
    /// `machines` lock, as a join is, so an id never ends up registered to an
    /// account and held by a static session. A new token ends the sessions of
    /// the one it replaces.
    pub(crate) async fn register_machine(
        &self,
        who: &Identity,
        id: &str,
        name: Option<&str>,
        allow: Option<&[String]>,
        confirmed: bool,
    ) -> Result<(MachineRecord, String), DirectoryError> {
        let pending = {
            let machines = self.machines.lock().expect("machines");
            if machines
                .get(id)
                .is_some_and(|m| matches!(m.registrant, Registrant::Static(_)))
                || self.mesh.static_connected(id)
            {
                return Err(DirectoryError::Conflict(
                    "computer id is connected with a relay token".into(),
                ));
            }
            // A machine on a static token has no record, so the directory
            // cannot see that it uses the label this id would get.
            if self.directory.get(id).is_none() {
                if let Some(label) = crate::share_web::derived_label(id) {
                    if !static_ids_with_label(&machines, &label).is_empty() {
                        return Err(crate::directory::share_label_conflict());
                    }
                }
            }
            self.directory
                .begin_register(who, id, name, allow, confirmed)?
        };
        let registered = self.directory.finish_register(pending).await?;
        // Whoever the registration left out (of the allowlist, or as the id
        // was removed and added again) loses their tickets with their access.
        self.reauthorize(Some(&[id.to_owned()]));
        self.drop_machine(id);
        self.mesh.forget_static(self, id);
        Ok(registered)
    }

    /// Whether `account` may run machine `id` with the machine token hashed
    /// `token_sha256`: it owns the record, the token is the current one, and
    /// the machine is not a detached Space.
    pub(crate) fn machine_token_stands(
        &self,
        id: &str,
        account: &str,
        token_sha256: Option<&str>,
    ) -> bool {
        self.directory.get(id).is_some_and(|r| {
            r.owner.id == account
                && token_sha256 == Some(r.token_sha256.as_str())
                && !self.directory.is_detached(&r)
        })
    }

    /// Ends the sessions of machine `id`, by tunnel or mesh, whose machine
    /// token no longer stands ([`Self::machine_token_stands`]), and cuts
    /// their clients. Call it after the directory changed: a join in progress
    /// then either sees the change or is dropped here. Whoever took the id
    /// since (a static token, another account, or the same one with a new
    /// token) keeps its session. Returns the mesh nodes forgotten.
    pub(crate) fn drop_machine(&self, id: &str) -> usize {
        let tunnel = {
            let mut machines = self.machines.lock().expect("machines");
            let revoked = machines.get(id).is_some_and(|m| match &m.registrant {
                Registrant::Static(_) => false,
                Registrant::Account(owner) => {
                    !self.machine_token_stands(id, owner, m.token_sha256.as_deref())
                }
            });
            if revoked {
                machines.remove(id)
            } else {
                None
            }
        };
        if let Some(m) = tunnel {
            m.cut_clients();
            m.abort.abort();
        }
        self.mesh.drop_machine(self, id)
    }

    /// Ends the mesh connections of `account`'s revoked (or replaced)
    /// devices. Call it after the device store changed.
    pub(crate) fn drop_revoked_devices(&self, account: &str) {
        self.mesh.drop_devices(account, |id| {
            self.devices.get(id).is_none_or(|d| d.revoked_at.is_some())
        });
    }

    /// The machine connected with a static relay token whose id derives
    /// share label `label`, when exactly one does.
    pub(crate) fn static_id_for_share_label(&self, label: &str) -> Option<String> {
        let machines = self.machines.lock().expect("machines");
        match static_ids_with_label(&machines, label)[..] {
            [id] => Some(id.to_owned()),
            _ => None,
        }
    }

    /// Connected machine ids.
    pub fn machine_ids(&self) -> Vec<String> {
        let mut ids: Vec<_> = self
            .machines
            .lock()
            .expect("machines")
            .keys()
            .cloned()
            .collect();
        ids.sort();
        ids
    }

    /// Status rows.
    pub fn status(&self) -> Vec<MachineStatus> {
        let mut rows: Vec<_> = self
            .machines
            .lock()
            .expect("machines")
            .values()
            .map(|m| MachineStatus {
                id: m.id.clone(),
                version: m.version.clone(),
                connected_at: m
                    .connected_at
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0),
                active_streams: m.active.load(Ordering::SeqCst),
                bytes_to_machine: m.counters.to_machine.load(Ordering::Relaxed),
                bytes_from_machine: m.counters.from_machine.load(Ordering::Relaxed),
            })
            .collect();
        rows.sort_by(|a, b| a.id.cmp(&b.id));
        rows
    }

    /// Drops every machine session (as if the relay process died).
    pub fn disconnect_all(&self) {
        for machine in self
            .machines
            .lock()
            .expect("machines")
            .drain()
            .map(|(_, m)| m)
        {
            machine.abort.abort();
        }
    }

    /// True once [`Self::drain`] has started: new tunnels are refused.
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    /// Waits (off the async workers, at most 20 s) until every state
    /// writer has put the last changes on disk: at shutdown.
    pub async fn flush_state(&self) {
        let storage = self.storage.clone();
        #[cfg(feature = "hosted")]
        let plans = self.plans.clone();
        let tcp = self.tcp.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let limit = Duration::from_secs(20);
            storage.flush_writers(limit);
            #[cfg(feature = "hosted")]
            if let Some(p) = plans {
                p.flush_blocking(limit);
            }
            if let Some(t) = tcp {
                t.flush_blocking(limit);
            }
        })
        .await;
    }

    /// Connection draining, run once the stop signal has arrived. In order:
    ///
    /// 1. New machine tunnels and mesh connections are refused (503 with
    ///    `Retry-After`: the relay that replaces this one takes them).
    ///    Heartbeats and streams already open keep working.
    /// 2. Waits, up to [`RelayConfig::drain`], for the open client streams
    ///    to finish. The tunnels stay up meanwhile, so nothing running is cut.
    /// 3. Closes every machine tunnel cleanly (yamux GoAway and a close
    ///    frame) and tells every mesh node to reconnect (close code 4000),
    ///    right before the process exits, so the relay that takes over the
    ///    state directory finds the lock free at once.
    ///
    /// Returns what happened, for the log.
    pub async fn drain(&self) -> DrainReport {
        let begun = Instant::now();
        self.draining.store(true, Ordering::SeqCst);
        let streams_at_start = self.streams.open();
        let machines = self.machine_ids().len();
        let mesh = self.mesh.connected();
        let deadline = begun + self.config.drain;
        while self.streams.open() > 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let streams_left = self.streams.open();
        let waited = begun.elapsed();
        // Orderly close first; the abort below only catches what did not end.
        for machine in self.machines.lock().expect("machines").values() {
            machine.handle.close();
        }
        self.mesh.disconnect_all();
        let flush = Instant::now() + Duration::from_millis(1000);
        while Instant::now() < flush && !self.machines.lock().expect("machines").is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if mesh > 0 {
            // The close frames are queued to each connection's writer.
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        self.disconnect_all();
        self.mesh.disconnect_all();
        DrainReport {
            machines,
            mesh,
            streams_at_start,
            streams_left,
            waited,
        }
    }

    /// Serves on `listener` until the future `shutdown` resolves. What a client
    /// may hold open without asking for anything is bounded, whatever the
    /// relay's mode: see [`HEADER_READ_TIMEOUT`] and [`MAX_HEADER_BYTES`].
    pub async fn serve(
        self,
        listener: tokio::net::TcpListener,
        shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> std::io::Result<()> {
        if self.config.mesh.enabled {
            crate::mesh::spawn(&self);
        }
        self.meter.spawn();
        self.budget.spawn();
        {
            let relay = self.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(3600));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                tick.tick().await; // the first tick is at start (done in try_new)
                loop {
                    tick.tick().await;
                    let relay = relay.clone();
                    let _ = tokio::task::spawn_blocking(move || relay.sweep_retention()).await;
                }
            });
        }
        #[cfg(feature = "hosted")]
        crate::team_sharing::spawn(&self);
        crate::tcp_shares::spawn(&self);
        crate::pool::spawn(&self);
        let router = self.router();
        let tracker = tokio_util::task::TaskTracker::new();
        let closing = CancellationToken::new();
        let stop = {
            let handle = self.clone();
            async move {
                shutdown.await;
                // Drain, then machines and mesh nodes reconnect at once, to the
                // relay that replaces this one (CUA-1774).
                handle.drain().await.log();
                // Keep the last minutes of usage and of mesh `last_seen`
                // across a restart.
                handle.meter.persist(true);
                handle.mesh.flush_last_seen();
                handle.budget.save();
                handle.flush_state().await;
            }
        };
        tokio::pin!(stop);
        loop {
            tokio::select! {
                () = &mut stop => break,
                accepted = listener.accept() => {
                    let (tcp, remote) = match accepted {
                        Ok(c) => c,
                        Err(e) => {
                            // Out of descriptors and the like: wait, do not spin.
                            tracing::warn!(%e, "accept failed");
                            tokio::time::sleep(Duration::from_millis(200)).await;
                            continue;
                        }
                    };
                    tracker.spawn(serve_connection(
                        tcp,
                        remote,
                        router.clone(),
                        closing.clone(),
                        self.config.client_keepalive,
                    ));
                }
            }
        }
        // Let requests in flight finish, for a moment.
        closing.cancel();
        tracker.close();
        let _ = tokio::time::timeout(Duration::from_secs(10), tracker.wait()).await;
        Ok(())
    }

    pub(crate) fn token_index(&self, headers: &HeaderMap) -> Option<usize> {
        let presented = bearer(headers, header::AUTHORIZATION.as_str())?;
        self.config.tokens.iter().position(|t| {
            use subtle::ConstantTimeEq as _;
            t.len() == presented.len() && bool::from(t.as_bytes().ct_eq(presented.as_bytes()))
        })
    }
}

/// The connection a request came on. Cancelled when its client is gone, and
/// to end it.
#[derive(Clone)]
pub(crate) struct ClientConnection(pub(crate) CancellationToken);

tokio::task_local! {
    /// Cancelled to end the HTTP/2 stream whose request is being answered.
    static CLIENT_STREAM: CancellationToken;
}

/// Runs the HTTP/2 streams of clients' connections, each so that it can be
/// ended by itself. hyper does not poll a response body while its client
/// takes nothing, so the body alone could not end its stream. Dropping the
/// task does: what waits to be sent is discarded, and the client gets a
/// `RST_STREAM`.
#[derive(Clone)]
struct ClientStreams;

impl<F> hyper::rt::Executor<F> for ClientStreams
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    fn execute(&self, stream: F) {
        let end = CancellationToken::new();
        let ended = end.clone().cancelled_owned();
        tokio::spawn(CLIENT_STREAM.scope(end, async move {
            tokio::select! {
                () = stream => {}
                () = ended => {}
            }
        }));
    }
}

/// How clients' connections are served.
fn client_http() -> hyper_util::server::conn::auto::Builder<ClientStreams> {
    let mut builder = hyper_util::server::conn::auto::Builder::new(ClientStreams);
    builder
        .http1()
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(HEADER_READ_TIMEOUT)
        .max_buf_size(MAX_HEADER_BYTES);
    builder
        .http2()
        .max_concurrent_streams(CLIENT_HTTP2_STREAMS)
        .max_send_buf_size(CLIENT_HTTP2_SEND_BYTES);
    builder
}

/// Serves one connection until it ends, `closing` is cancelled, its client is
/// gone ([`crate::client_socket`]), or it has had no request open for
/// [`HEADER_READ_TIMEOUT`].
///
/// hyper's own header timeout starts only once it knows the protocol, and it
/// has none for HTTP/2: a client that sends nothing, part of an HTTP/2
/// preface, or a preface and no request would hold its descriptor for good.
async fn serve_connection(
    tcp: tokio::net::TcpStream,
    remote: SocketAddr,
    router: Router,
    closing: CancellationToken,
    keepalive: Duration,
) {
    use tower::ServiceExt as _;
    let (io, gone) = ClientSocket::watch(tcp, keepalive);
    let (open, mut requests) = tokio::sync::watch::channel(0usize);
    let open = Arc::new(open);
    let service = {
        let open = open.clone();
        let gone = gone.clone();
        hyper::service::service_fn(move |mut request: http::Request<hyper::body::Incoming>| {
            request
                .extensions_mut()
                .insert(axum::extract::ConnectInfo(remote));
            request
                .extensions_mut()
                .insert(ClientConnection(gone.clone()));
            let answer = router.clone().oneshot(request.map(axum::body::Body::new));
            let request = OpenRequest::new(&open);
            async move {
                let response = answer.await?;
                Ok::<_, std::convert::Infallible>(response.map(|body| OpenBody {
                    body,
                    rest: bytes::Bytes::new(),
                    _request: request,
                }))
            }
        })
    };
    let builder = client_http();
    // Upgrades are needed for the machines' tunnels and WebSockets.
    let connection = builder.serve_connection_with_upgrades(TokioIo::new(io), service);
    tokio::pin!(connection);
    let mut told = false;
    loop {
        tokio::select! {
            _ = &mut connection => return,
            // It may be waiting for a computer, not for its client.
            () = gone.cancelled() => return,
            () = idle(&mut requests) => {
                // Told to go once already, and still here with nothing to do.
                if told {
                    return;
                }
            }
            () = closing.cancelled(), if !told => {}
        }
        // Ends an idle connection; HTTP/2 announces it first, so a request
        // already on its way is answered.
        told = true;
        connection.as_mut().graceful_shutdown();
    }
}

/// Resolves once no request has been open for [`HEADER_READ_TIMEOUT`].
/// The caller keeps a sender of `requests`.
async fn idle(requests: &mut tokio::sync::watch::Receiver<usize>) {
    loop {
        let open = *requests.borrow_and_update() > 0;
        if open {
            let _ = requests.changed().await;
        } else if tokio::time::timeout(HEADER_READ_TIMEOUT, requests.changed())
            .await
            .is_err()
        {
            return;
        }
    }
}

/// Counts a request as open on its connection until this is dropped.
struct OpenRequest(Arc<tokio::sync::watch::Sender<usize>>);

impl OpenRequest {
    fn new(open: &Arc<tokio::sync::watch::Sender<usize>>) -> Self {
        open.send_modify(|n| *n += 1);
        Self(open.clone())
    }
}

impl Drop for OpenRequest {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

/// Most bytes of a response handed to the connection at once.
const PIECE_BYTES: usize = 16 * 1024;

/// A response body: its request is open until this is sent or given up. Handed
/// over in pieces of [`PIECE_BYTES`], so that it is not done while a slow
/// client still has much of it to read.
struct OpenBody {
    body: axum::body::Body,
    /// What is left of the last frame.
    rest: bytes::Bytes,
    _request: OpenRequest,
}

impl http_body::Body for OpenBody {
    type Data = bytes::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        use std::task::Poll;
        if self.rest.is_empty() {
            match std::task::ready!(std::pin::Pin::new(&mut self.body).poll_frame(cx)) {
                Some(Ok(frame)) => match frame.into_data() {
                    Ok(data) => self.rest = data,
                    Err(trailers) => return Poll::Ready(Some(Ok(trailers))),
                },
                end => return Poll::Ready(end),
            }
        }
        let len = self.rest.len().min(PIECE_BYTES);
        let piece = self.rest.split_to(len);
        Poll::Ready(Some(Ok(http_body::Frame::data(piece))))
    }

    fn is_end_stream(&self) -> bool {
        self.rest.is_empty() && self.body.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        let (body, rest) = (self.body.size_hint(), self.rest.len() as u64);
        let mut hint = http_body::SizeHint::new();
        hint.set_lower(body.lower().saturating_add(rest));
        if let Some(upper) = body.upper().and_then(|n| n.checked_add(rest)) {
            hint.set_upper(upper);
        }
        hint
    }
}

/// `<token>` of `name: Bearer <token>`.
pub(crate) fn bearer<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            let (scheme, rest) = v.split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then_some(rest.trim())
        })
        .filter(|t| !t.is_empty())
}

/// The account token a client presented, if any.
pub(crate) fn account_token(headers: &HeaderMap) -> Option<&str> {
    bearer(headers, RELAY_AUTHORIZATION_HEADER)
        .or_else(|| bearer(headers, header::AUTHORIZATION.as_str()))
}

/// The answer to a new tunnel while the relay drains for a restart.
pub(crate) fn draining_response() -> Response {
    let mut response = text(
        StatusCode::SERVICE_UNAVAILABLE,
        "the relay is restarting; try again shortly",
    );
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    response
}

pub(crate) fn text(status: StatusCode, message: impl Into<String>) -> Response {
    let mut response = (status, message.into()).into_response();
    response
        .extensions_mut()
        .insert(crate::conn_metrics::RelayStatus(status));
    response
}

/// gRPC status codes the relay produces itself.
#[derive(Clone, Copy)]
enum GrpcCode {
    Unauthenticated = 16,
    PermissionDenied = 7,
    Unavailable = 14,
    ResourceExhausted = 8,
    NotFound = 5,
    InvalidArgument = 3,
}

/// gRPC methods that hold a session open (process and terminal streams,
/// window and directory watches). Everything else (list, health, file
/// transfers, unary calls) is short and never counts as a session.
const SESSION_GRPC_METHODS: &[&str] = &[
    "/cua.env.v1.ProcessService/StartProcess",
    "/cua.env.v1.ProcessService/ConnectProcess",
    "/cua.env.v1.ProcessService/StreamInput",
    "/cua.env.v1.WindowsService/WatchWindows",
    "/cua.env.v1.FilesystemService/WatchDir",
];

/// Whether a request is a gRPC or gRPC-Web call to a session-holding method.
/// Matched on the path suffix, since the relay may sit under a prefix.
fn holds_grpc_session(headers: &HeaderMap, path: &str) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("application/grpc"))
        && SESSION_GRPC_METHODS.iter().any(|m| path.ends_with(m))
}

/// Refuses a client request. gRPC and gRPC-Web callers get a trailers-only
/// gRPC status (HTTP 200 + `grpc-status`), so SDKs see the right code
/// instead of an opaque HTTP error; everyone else gets `status`.
fn refuse(
    headers: &HeaderMap,
    status: StatusCode,
    code: GrpcCode,
    message: impl Into<String>,
) -> Response {
    refuse_as(headers, status, code, message, &[])
}

/// The `code` of the JSON body an offline computer is refused with.
pub const COMPUTER_OFFLINE: &str = "computer_offline";

/// Whether a media-type essence (`type/subtype`, with parameters stripped) is
/// JSON (`application/json`) or uses a `+json` structured syntax suffix.
fn is_json_media_type(essence: &str) -> bool {
    if essence.eq_ignore_ascii_case("application/json") {
        return true;
    }
    let Some((type_part, subtype_part)) = essence.split_once('/') else {
        return false;
    };
    if type_part.is_empty()
        || subtype_part.contains('/')
        || type_part.chars().any(char::is_whitespace)
        || subtype_part.chars().any(char::is_whitespace)
    {
        return false;
    }
    let suffix_len = "+json".len();
    subtype_part.len() > suffix_len
        && subtype_part
            .get(subtype_part.len() - suffix_len..)
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case("+json"))
}

/// Whether a (non-gRPC) caller speaks JSON: it sends a JSON `Content-Type` or
/// accepts a JSON media type with a positive quality value across its `Accept`
/// headers (the Mobile PWA's `fetch` calls do). Wildcards such as `*/*`,
/// `q=0` rejections, browsers navigating to a page, and `curl` keep the
/// plain-text answer.
fn speaks_json(headers: &HeaderMap) -> bool {
    let sends_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .map(str::trim)
        .is_some_and(is_json_media_type);
    if sends_json {
        return true;
    }
    headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|range| {
            let mut parts = range.split(';');
            let essence = parts.next().map_or("", str::trim);
            if !is_json_media_type(essence) {
                return false;
            }
            !parts.any(|param| {
                let Some((key, value)) = param.split_once('=') else {
                    return false;
                };
                key.trim().eq_ignore_ascii_case("q")
                    && !value
                        .trim()
                        .parse::<f32>()
                        .is_ok_and(|q| q.is_finite() && q > 0.0)
            })
        })
}

/// Refuses a request for a computer that is not connected: HTTP 502 and the
/// `offline` route marker and connection outcome (a sleeping Mac, not a
/// relay fault).
///
/// - gRPC and gRPC-Web callers get `grpc-status: 14` (UNAVAILABLE), as for any
///   [`refuse`].
/// - JSON callers get `{"code": "computer_offline", "machineId", "error",
///   "message"}`, so a client can say "your computer is offline" instead of
///   showing an opaque gateway error.
/// - Everyone else gets the plain-text message.
///
/// Every refusal is logged (the machine id, never a credential), so rejected
/// client requests can be told from silence when triaging an incident.
fn refuse_offline(headers: &HeaderMap, id: &str) -> Response {
    let status = StatusCode::BAD_GATEWAY;
    let message = format!("computer {id:?} is not connected");
    let grpc = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("application/grpc"));
    let json = !grpc && speaks_json(headers);
    // `id` comes from the request path: `?` escapes anything unprintable.
    tracing::warn!(
        machine = ?id,
        status = status.as_u16(),
        protocol = if grpc { "grpc" } else if json { "json" } else { "http" },
        "request refused: computer not connected"
    );
    let mut response = if json {
        let body = serde_json::json!({
            "code": COMPUTER_OFFLINE,
            "machineId": id,
            "error": message,
            "message": message,
        });
        let mut response = (status, axum::Json(body)).into_response();
        response
            .extensions_mut()
            .insert(crate::conn_metrics::RelayStatus(status));
        response
    } else {
        refuse(headers, status, GrpcCode::Unavailable, message)
    };
    if !grpc {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
        .extensions_mut()
        .insert(crate::conn_metrics::Offline);
    response
}

/// Refuses a request because the relay forwards no more traffic for now:
/// `503` with the reason in plain words, its code in `x-cua-relay-error`, and
/// when to come back.
fn refuse_over_budget(
    relay: &Relay,
    headers: &HeaderMap,
    refusal: crate::egress::Refusal,
) -> Response {
    let wait = over_budget_wait(relay, &refusal);
    let wait_ms = wait.saturating_mul(1000).to_string();
    let response = refuse_as(
        headers,
        StatusCode::SERVICE_UNAVAILABLE,
        GrpcCode::ResourceExhausted,
        refusal.message(),
        &[("kind", refusal.code()), ("retry_after_ms", &wait_ms)],
    );
    mark_over_budget(response, &refusal, wait)
}

/// Seconds after which a request refused with `refusal` is worth repeating.
pub(crate) fn over_budget_wait(relay: &Relay, refusal: &crate::egress::Refusal) -> u64 {
    match refusal {
        crate::egress::Refusal::LimitReached { resets_at, .. } => resets_at
            .saturating_sub(relay.budget.clock().unix_secs())
            .max(1),
        crate::egress::Refusal::Unsaved | crate::egress::Refusal::Claiming => 5,
    }
}

/// The headers every answer refused with `refusal` carries.
pub(crate) fn mark_over_budget(
    mut response: Response,
    refusal: &crate::egress::Refusal,
    wait: u64,
) -> Response {
    let h = response.headers_mut();
    h.insert(
        "x-cua-relay-error",
        HeaderValue::from_static(refusal.code()),
    );
    h.insert(header::RETRY_AFTER, HeaderValue::from(wait));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// The `ErrorInfo.metadata["kind"]` of a refused thread grant
/// ([`thread_grant`]): clients tell it from any other refusal by it.
pub const THREAD_GRANT_REFUSED: &str = "thread_grant_refused";

/// [`refuse`], with `ErrorInfo.metadata` for clients to match on (`kind`).
fn refuse_as(
    headers: &HeaderMap,
    status: StatusCode,
    code: GrpcCode,
    message: impl Into<String>,
    metadata: &[(&str, &str)],
) -> Response {
    let message = message.into();
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .filter(|ct| ct.starts_with("application/grpc"));
    let Some(content_type) = content_type else {
        return text(status, message);
    };
    // gRPC callers see HTTP 200; connection metrics keep the relay's status.
    let mark = |mut response: Response| {
        response
            .extensions_mut()
            .insert(crate::conn_metrics::RelayStatus(status));
        response
    };
    let encoded = percent_encode_grpc(&message);
    let details = {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD_NO_PAD
            .encode(status_details(code, &message, metadata))
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header("grpc-status", (code as i32).to_string())
        .header("grpc-message", encoded)
        .header("grpc-status-details-bin", details)
        .body(Body::empty())
        .map(mark)
        .unwrap_or_else(|_| text(status, message))
}

fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn put_bytes(out: &mut Vec<u8>, field: u64, bytes: &[u8]) {
    put_varint(out, (field << 3) | 2);
    put_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

/// `google.rpc.Status{code, message, details: [Any(cua.env.v1.ErrorInfo)]}`,
/// encoded by hand so the relay needs no protobuf toolchain. `ErrorInfo`
/// reasons follow `cua.env.v1.ErrorReason`.
fn status_details(code: GrpcCode, message: &str, metadata: &[(&str, &str)]) -> Vec<u8> {
    let reason: u64 = match code {
        GrpcCode::Unauthenticated => 1,  // ERROR_REASON_UNAUTHENTICATED
        GrpcCode::PermissionDenied => 3, // ERROR_REASON_PERMISSION_DENIED
        GrpcCode::Unavailable | GrpcCode::NotFound => 8, // ERROR_REASON_TARGET_UNAVAILABLE
        GrpcCode::ResourceExhausted => 20, // ERROR_REASON_RATE_LIMITED
        GrpcCode::InvalidArgument => 0,
    };
    let mut info = Vec::new();
    if reason != 0 {
        put_varint(&mut info, 1 << 3);
        put_varint(&mut info, reason);
    }
    put_bytes(&mut info, 2, message.as_bytes());
    for (key, value) in metadata {
        // `map<string, string> metadata = 4`: one {key, value} entry each.
        let mut entry = Vec::new();
        put_bytes(&mut entry, 1, key.as_bytes());
        put_bytes(&mut entry, 2, value.as_bytes());
        put_bytes(&mut info, 4, &entry);
    }
    let mut any = Vec::new();
    put_bytes(&mut any, 1, b"type.googleapis.com/cua.env.v1.ErrorInfo");
    put_bytes(&mut any, 2, &info);
    let mut status = Vec::new();
    put_varint(&mut status, 1 << 3);
    put_varint(&mut status, code as u64);
    put_bytes(&mut status, 2, message.as_bytes());
    put_bytes(&mut status, 3, &any);
    status
}

/// Percent-encodes a `grpc-message` value (gRPC over HTTP/2 spec).
fn percent_encode_grpc(message: &str) -> String {
    message
        .bytes()
        .map(|b| {
            if (0x20..=0x7e).contains(&b) && b != b'%' {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

async fn machine_connect(
    state: State<Relay>,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>,
) -> Response {
    let mut response = match upgrade {
        Ok(upgrade) => machine_connect_inner(state, headers, upgrade).await,
        // Not a WebSocket handshake: refused before the relay looks at it.
        Err(rejection) => {
            let mut response = rejection.into_response();
            let status = response.status();
            response
                .extensions_mut()
                .insert(crate::conn_metrics::RelayStatus(status));
            response
        }
    };
    response
        .extensions_mut()
        .insert(crate::conn_metrics::Kind::Machine);
    response
}

async fn machine_connect_inner(
    State(relay): State<Relay>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let Some(id) = headers
        .get(MACHINE_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .filter(|id| valid_machine_id(id))
    else {
        return text(StatusCode::BAD_REQUEST, "missing or invalid computer id");
    };
    if relay.is_draining() {
        return draining_response();
    }
    let credential = if let Some(index) = relay.token_index(&headers) {
        if relay.directory.get(&id).is_some() {
            return text(
                StatusCode::CONFLICT,
                "computer id is registered to an account",
            );
        }
        JoinCredential {
            registrant: Registrant::Static(index),
            token_sha256: None,
        }
    } else {
        let record = bearer(&headers, header::AUTHORIZATION.as_str())
            .filter(|t| t.starts_with(MACHINE_TOKEN_PREFIX))
            .and_then(|t| relay.machine_for_token(t));
        match record {
            Some(record) if record.id == id && relay.directory.is_detached(&record) => {
                return text(StatusCode::FORBIDDEN, crate::api::DETACHED_MESSAGE)
            }
            Some(record) if record.id == id => JoinCredential {
                registrant: Registrant::Account(record.owner.id),
                token_sha256: Some(record.token_sha256),
            },
            Some(_) => {
                return text(
                    StatusCode::FORBIDDEN,
                    "computer token belongs to another computer id",
                )
            }
            None => {
                let reason = match bearer(&headers, header::AUTHORIZATION.as_str()) {
                    None => Reason::MissingToken,
                    Some(t) if t.starts_with(MACHINE_TOKEN_PREFIX) => Reason::UnknownMachineToken,
                    Some(_) => Reason::InvalidRelayToken,
                };
                auth_log::rejected(&headers, Route::Connect, reason, None);
                return text(StatusCode::UNAUTHORIZED, "invalid relay token");
            }
        }
    };
    // After the credential is checked: a computer the relay does not know
    // (removed, rotated) is refused with a 401 that holds no state and takes no
    // slot, so a crowd of stale tokens cannot starve real machines of joins.
    // A reconnect storm (every machine back at once after a restart) is let
    // in at a steady rate; the rest are told when to come back. The
    // registrant's own share comes first, so one that reconnects in a loop is
    // refused without spending what the others need.
    let (rate, burst) = (relay.config.join_rate_per_sec, relay.config.join_burst);
    let share = match &credential.registrant {
        Registrant::Account(_) => {
            Share::account(relay.config.max_machines_per_account, rate, burst)
        }
        Registrant::Static(_) => {
            Share::static_token(relay.config.max_machines_per_token, rate, burst)
        }
    };
    let admitted = relay.join_admission.lock().expect("join admission").admit(
        &credential.registrant,
        share,
        Instant::now(),
    );
    if let Err(throttled) = admitted {
        let (wait, message) = match throttled {
            Throttled::Registrant(wait) => (
                wait,
                "too many joins for this account or token; try again shortly",
            ),
            Throttled::Relay(wait) => (wait, "the relay is busy; try again shortly"),
        };
        let unit = {
            use rand::Rng as _;
            rand::thread_rng().gen::<f64>()
        };
        let secs = crate::join_limit::retry_after_secs(wait, Duration::from_secs(5), unit);
        let mut response = text(StatusCode::SERVICE_UNAVAILABLE, message);
        if let Ok(v) = HeaderValue::from_str(&secs.to_string()) {
            response.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return response;
    }
    let version = headers
        .get(VERSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .chars()
        .take(64)
        .collect::<String>();
    let phone_support = headers
        .get(PHONE_SUPPORT_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim() == "1");
    // Refuses what is already known to fail, with an HTTP status. The join is
    // settled after the upgrade.
    let checked = {
        let machines = relay.machines.lock().expect("machines");
        relay.check_join(&machines, &id, &credential)
    };
    if let Err(refusal) = checked {
        return text(refusal.status, refusal.message);
    }
    let owner = match &credential.registrant {
        Registrant::Account(owner) => Some(owner.clone()),
        Registrant::Static(_) => None,
    };
    let jwks = owner.as_ref().map(|_| {
        use base64::Engine as _;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(relay.key.jwks().to_string())
    });
    let mut response = upgrade
        .max_message_size(mux::MAX_MESSAGE_BYTES)
        .max_frame_size(mux::MAX_MESSAGE_BYTES)
        // Allocated per tunnel up front, however idle it is.
        .read_buffer_size(mux::READ_BUFFER_BYTES)
        .on_upgrade(move |socket| async move {
            // Joins, registrations, removals and a drain can all happen while
            // the upgrade completes, so the join is checked again under the
            // same lock as the insert. A refused one leaves the sessions
            // already in untouched.
            let joined = {
                let mut machines = relay.machines.lock().expect("machines");
                // The drain closes what is registered: it would not see a
                // tunnel that joins after it.
                let checked = if relay.is_draining() {
                    Err(JoinRefusal::DRAINING)
                } else {
                    relay.check_join(&machines, &id, &credential)
                };
                match checked {
                    Err(refusal) => Err((refusal, socket)),
                    Ok(()) => {
                        let (inbound_tx, inbound_rx) = mpsc::channel(64);
                        let (handle, driver) = mux::spawn(
                            WsIo::new(socket),
                            yamux::Mode::Client,
                            inbound_tx,
                            relay.config.machine_max_streams,
                            relay.config.machine_window_bytes,
                        );
                        let machine = Arc::new(Machine {
                            id: id.clone(),
                            registrant: credential.registrant,
                            token_sha256: credential.token_sha256,
                            version,
                            phone_support,
                            connected_at: SystemTime::now(),
                            generation: relay.generation.fetch_add(1, Ordering::SeqCst),
                            handle,
                            counters: Arc::default(),
                            active: AtomicU32::new(0),
                            last_heartbeat: Mutex::new(Instant::now()),
                            abort: driver.abort_handle(),
                            clients_cut: Mutex::default(),
                            user_cuts: Mutex::default(),
                            clients: Mutex::default(),
                        });
                        let replaced = machines.insert(id.clone(), machine.clone());
                        Ok((machine, driver, inbound_rx, replaced))
                    }
                }
            };
            let (machine, driver, mut inbound_rx, replaced) = match joined {
                Ok(joined) => joined,
                Err((refusal, socket)) => {
                    tracing::info!(machine = %id, reason = refusal.message, "machine refused after the upgrade");
                    refusal.close(socket).await;
                    return;
                }
            };
            if let Some(old) = replaced {
                // Both versions and the old session's age: two installs that
                // share one computer id (and replace each other every few
                // seconds) show as two versions alternating.
                tracing::info!(
                    machine = %id,
                    version = %machine.version,
                    old_version = %old.version,
                    old_age_s = old.connected_at.elapsed().map_or(0, |d| d.as_secs()),
                    "replacing previous session"
                );
                old.cut_clients();
                old.abort.abort();
            }
            tracing::info!(machine = %id, "machine connected");
            // Heartbeat streams opened by the machine: echo one byte.
            let echo_machine = machine.clone();
            let idle = relay.config.machine_idle_timeout;
            let echo = tokio::spawn(async move {
                // A machine opens one at a time; each may hold a whole stream
                // window, which no stream budget counts.
                let slots = Arc::new(tokio::sync::Semaphore::new(MAX_HEARTBEATS));
                while let Some(mut stream) = inbound_rx.recv().await {
                    let Ok(slot) = slots.clone().try_acquire_owned() else {
                        continue;
                    };
                    let machine = echo_machine.clone();
                    tokio::spawn(tokio::time::timeout(idle, async move {
                        let _slot = slot;
                        let mut buf = [0u8; 1];
                        if stream.read_exact(&mut buf).await.is_ok() && buf[0] == HEARTBEAT_BYTE {
                            *machine.last_heartbeat.lock().expect("heartbeat") = Instant::now();
                            let _ = stream.write_all(&buf).await;
                            let _ = stream.flush().await;
                        }
                        let _ = stream.close().await;
                    }));
                }
            });
            let watchdog_machine = machine.clone();
            let watchdog = tokio::spawn(async move {
                loop {
                    tokio::time::sleep(idle / 4).await;
                    if watchdog_machine.last_heartbeat.lock().expect("heartbeat").elapsed() > idle {
                        tracing::info!(machine = %watchdog_machine.id, "no heartbeat; dropping machine");
                        watchdog_machine.abort.abort();
                        return;
                    }
                }
            });
            let ended = driver.await;
            echo.abort();
            watchdog.abort();
            machine.cut_clients();
            let mut machines = relay.machines.lock().expect("machines");
            if machines
                .get(&id)
                .is_some_and(|m| m.generation == machine.generation)
            {
                machines.remove(&id);
            }
            let reason = match ended {
                Ok(Ok(())) => "closed by the computer".to_owned(),
                Ok(Err(e)) => e.to_string(),
                Err(_) => "closed by the relay".to_owned(),
            };
            tracing::info!(machine = %id, %reason, "machine disconnected");
        });
    if let (Some(owner), Some(jwks)) = (owner, jwks) {
        if let (Ok(owner), Ok(jwks)) = (HeaderValue::from_str(&owner), HeaderValue::from_str(&jwks))
        {
            response
                .headers_mut()
                .insert(assertion::OWNER_HEADER, owner);
            response.headers_mut().insert(assertion::JWKS_HEADER, jwks);
        }
    }
    response
}

async fn mesh_status(State(relay): State<Relay>, headers: HeaderMap) -> Response {
    if let Err(refused) = require_admin(&relay, &headers) {
        return refused;
    }
    axum::Json(crate::mesh::status(&relay)).into_response()
}

/// How long `/readyz` waits for a fresh write probe, and for the report
/// (free space is a `statvfs` on the volume), before answering without them.
const READYZ_PROBE_WAIT: Duration = Duration::from_millis(500);
const READYZ_REPORT_WAIT: Duration = Duration::from_secs(2);

/// `GET /readyz`: writes, fsyncs and removes a small file in the state
/// directory and reports free space and each store's last write; 503 when
/// the probe fails or a store's last write failed. Liveness is `/healthz`.
async fn readyz(State(relay): State<Relay>, headers: HeaderMap) -> Response {
    // With phone support on, the details (disk space, store state, mesh size)
    // are for the operator: without the admin token the answer is only
    // whether the relay is ready.
    let details = relay.config.push.is_none() || require_admin(&relay, &headers).is_ok();
    let storage = relay.storage.clone();
    // The disk must never hold this answer: a stalled volume (an I/O pause)
    // has no effect on serving, so the probe runs in the background (one at
    // a time) and we wait for it only briefly. A probe stuck for
    // `PROBE_STUCK` is reported as failing; shorter pauses keep the last
    // result.
    let refresh = {
        let storage = storage.clone();
        tokio::task::spawn_blocking(move || {
            let _ = storage.probe();
        })
    };
    let _ = tokio::time::timeout(READYZ_PROBE_WAIT, refresh).await;
    let report = {
        let storage = storage.clone();
        tokio::time::timeout(
            READYZ_REPORT_WAIT,
            tokio::task::spawn_blocking(move || storage.report_nowait()),
        )
        .await
    };
    let (ready, mut body) = match report {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => (
            false,
            serde_json::json!({"ready": false, "error": e.to_string()}),
        ),
        Err(_) => (
            false,
            serde_json::json!({"ready": false, "error": "state volume not answering"}),
        ),
    };
    if !details {
        body = serde_json::json!({ "ready": ready });
    } else {
        body["mesh_nodes_connected"] = serde_json::json!(relay.mesh.connected());
    }
    let (status, marker) = if ready {
        (StatusCode::OK, crate::route_marker::RouteMarker::Ok)
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            crate::route_marker::RouteMarker::NotReady,
        )
    };
    let mut response = (status, axum::Json(body)).into_response();
    crate::route_marker::stamp(&mut response, marker);
    response
}

/// `GET /metrics`: the state counters in Prometheus text format (no
/// account data).
async fn metrics(State(relay): State<Relay>, headers: HeaderMap) -> Response {
    // Operational counters are the operator's: with phone support on they
    // need the admin token (a scrape sends it as a bearer).
    if relay.config.push.is_some() {
        if let Err(r) = require_admin(&relay, &headers) {
            return r;
        }
    }
    let storage = relay.storage.clone();
    #[cfg_attr(not(feature = "hosted"), allow(unused_mut))]
    let mut text = tokio::task::spawn_blocking(move || storage.metrics())
        .await
        .unwrap_or_default();
    text.push_str(&relay.conns.render());
    text.push_str(&relay.mesh.metrics());
    text.push_str(&relay.budget.metrics());
    text.push_str(&crate::auth_log::metrics());
    text.push_str(&crate::process_memory::metrics());
    text.push_str(&format!(
        "# HELP cua_relay_client_streams Client streams open now, across every machine.\n\
         # TYPE cua_relay_client_streams gauge\n\
         cua_relay_client_streams {}\n\
         # HELP cua_relay_client_streams_budget_used What they take of the budget (an unfinished HTTP/2 upload counts for three).\n\
         # TYPE cua_relay_client_streams_budget_used gauge\n\
         cua_relay_client_streams_budget_used {}\n\
         # HELP cua_relay_client_streams_budget Most client streams open at once (the memory budget, S7).\n\
         # TYPE cua_relay_client_streams_budget gauge\n\
         cua_relay_client_streams_budget {}\n\
         # HELP cua_relay_client_streams_refused_total Client streams refused because the budget was spent.\n\
         # TYPE cua_relay_client_streams_refused_total counter\n\
         cua_relay_client_streams_refused_total {}\n",
        relay.streams.open(),
        relay.streams.used(),
        relay.config.max_global_streams,
        relay.streams_refused.load(Ordering::Relaxed),
    ));
    #[cfg(feature = "hosted")]
    {
        text.push_str(&relay.org.metrics());
        if let Some(plans) = &relay.plans {
            text.push_str(&plans.metrics());
        }
    }
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        text,
    )
        .into_response()
}

/// Checks the admin token (`/relay/v1/*` admin views).
#[allow(clippy::result_large_err)]
pub(crate) fn require_admin(relay: &Relay, headers: &HeaderMap) -> Result<(), Response> {
    let Some(admin) = relay.config.admin_token.as_deref() else {
        return Err(text(StatusCode::NOT_FOUND, "admin endpoint disabled"));
    };
    let ok = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|t| {
            use subtle::ConstantTimeEq as _;
            t.len() == admin.len() && bool::from(t.as_bytes().ct_eq(admin.as_bytes()))
        });
    if !ok {
        let reason = if headers.contains_key(header::AUTHORIZATION) {
            Reason::InvalidAdminToken
        } else {
            Reason::MissingToken
        };
        auth_log::rejected(headers, Route::Admin, reason, None);
        return Err(text(StatusCode::UNAUTHORIZED, "invalid admin token"));
    }
    Ok(())
}

async fn machine_list(State(relay): State<Relay>, headers: HeaderMap) -> Response {
    if let Err(r) = require_admin(&relay, &headers) {
        return r;
    }
    axum::Json(relay.status()).into_response()
}

/// Resolves the machine and the path to forward for a client request. When
/// a host-mode domain is configured, path mode (`/m/<id>/…`) is refused:
/// every machine gets its own subdomain instead of sharing the relay's own
/// origin, so one machine's response can no longer be used against another
/// machine's viewer or against the relay's own pages (S6). Self-host a
/// relay without `--host-domain` to keep path mode (single registrable
/// origin, no wildcard certificate needed).
#[cfg(test)]
fn route(relay: &Relay, uri: &Uri, headers: &HeaderMap) -> Option<(String, String, String)> {
    route_ex(relay, uri, headers).map(|r| (r.id, r.forwarded, r.prefix))
}

/// A request for a `cua share` link, as the relay sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShareCtx {
    pub(crate) kind: crate::share_web::ShareKind,
    /// The share id (private) or token (public).
    pub(crate) sid: String,
    /// The request came in on the share's own origin
    /// (`s<id>-<machine>.<domain>`), not on the machine's origin or in
    /// path mode.
    pub(crate) isolated: bool,
    /// The `Host` the client used.
    pub(crate) host: String,
}

/// Where a client request goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Routed {
    pub(crate) id: String,
    pub(crate) forwarded: String,
    pub(crate) prefix: String,
    pub(crate) share: Option<ShareCtx>,
}

fn route_ex(relay: &Relay, uri: &Uri, headers: &HeaderMap) -> Option<Routed> {
    let path = uri.path();
    let query = uri.query().map(|q| format!("?{q}")).unwrap_or_default();
    let domain = relay.config.host_domain.as_deref();
    let host_header = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let share_of = |forwarded: &str| {
        crate::share_web::share_of_path(forwarded.split('?').next().unwrap_or(forwarded)).map(
            |(kind, sid)| ShareCtx {
                kind,
                sid,
                isolated: false,
                host: host_header.clone(),
            },
        )
    };
    if let Some(rest) = path.strip_prefix("/m/") {
        if domain.is_some() && !relay.config.keep_path_mode {
            return None;
        }
        let (id, tail) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let forwarded = format!("{tail}{query}");
        let share = share_of(&forwarded);
        return Some(Routed {
            id: id.to_owned(),
            forwarded,
            prefix: format!("/m/{id}"),
            share,
        });
    }
    let label = relay.host_label(&host_header)?;
    // A share's own origin: the path is the shared app's, rewritten for
    // the machine.
    if let Some(parsed) = crate::share_web::parse_label(&label) {
        let (_, id) = relay.share_origin(&host_header)?;
        return Some(Routed {
            id,
            forwarded: crate::share_web::machine_path(&parsed, path, uri.query()),
            prefix: String::new(),
            share: Some(ShareCtx {
                kind: parsed.kind,
                sid: parsed.sid,
                isolated: true,
                host: host_header,
            }),
        });
    }
    let forwarded = format!("{path}{query}");
    let share = share_of(&forwarded);
    Some(Routed {
        id: label,
        forwarded,
        prefix: String::new(),
        share,
    })
}

/// Where a browser that opened a path-mode share link
/// (`<relay>/m/<id>/share/<key>/…`, `…/share/pub/<token>/…`) on a relay that
/// now has a host domain and keeps path mode should go instead: the same
/// path on the share's own origin, `<s|p><key>-<share label>.<domain>`.
///
/// Only requests without an account credential header are redirected (a
/// browser never sends one; a tool that does keeps getting path mode), and
/// only when the label is well formed, so anything else is routed as before.
fn legacy_share_redirect(relay: &Relay, uri: &Uri, headers: &HeaderMap) -> Option<String> {
    let domain = relay.config.host_domain.as_deref()?;
    if !relay.config.keep_path_mode
        || headers.contains_key(header::AUTHORIZATION)
        || headers.contains_key(RELAY_AUTHORIZATION_HEADER)
        || headers.contains_key("x-cua-env-authorization")
    {
        return None;
    }
    let rest = uri.path().strip_prefix("/m/")?;
    let (id, tail) = rest.split_once('/')?;
    let tail = format!("/{tail}");
    let (kind, sid) = crate::share_web::share_of_path(&tail)?;
    let (letter, base) = match kind {
        crate::share_web::ShareKind::Public => ('p', format!("/share/pub/{sid}")),
        crate::share_web::ShareKind::Private => ('s', format!("/share/{sid}")),
    };
    let machine = match relay.directory.get(id) {
        Some(record) => record.share_label,
        None => crate::share_web::derived_label(id)?,
    };
    let label = format!("{letter}{sid}-{machine}");
    crate::share_web::parse_label(&label)?;
    let path = tail.strip_prefix(&base)?;
    let path = if path.is_empty() { "/" } else { path };
    if !path.starts_with('/') {
        return None;
    }
    let query = uri.query().map(|q| format!("?{q}")).unwrap_or_default();
    let scheme = relay.share_scheme(headers);
    Some(format!("{scheme}://{label}.{domain}{path}{query}"))
}

/// The address a request came from, for the public-share rate limit: the
/// socket peer, or, when the peer is a configured trusted proxy, the client
/// address it forwarded (see [`crate::proxies`]).
fn client_ip(trusted: &crate::proxies::TrustedProxies, request: &Request) -> String {
    let Some(peer) = request
        .extensions()
        .get::<axum::extract::ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip())
    else {
        return "unknown".into();
    };
    let xff = request
        .headers()
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok());
    trusted.client_ip(peer, xff).to_string()
}

/// Marker attached to a forwarded response on an isolated share origin
/// (`s<id>-<machine>.<domain>`), so [`security_headers`] keeps
/// `X-Frame-Options` aligned with `frame-ancestors 'self'`.
#[derive(Clone, Copy)]
struct IsolatedShareResponse;

/// Applies standard HTTP security response headers across relay responses.
///
/// Leaves `1xx` responses (including `101 Switching Protocols` WebSocket
/// upgrades) untouched so upgrade handshakes stay intact. Always enforces
/// `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`, and
/// `X-Frame-Options: DENY` (except forwarded responses on isolated share
/// origins, which default to `SAMEORIGIN` to match `frame-ancestors 'self'`).
/// Sets `Cache-Control: no-store` on all non-gRPC responses unless a
/// non-error response already declared an explicit `Cache-Control` (such as
/// embedded static viewer assets).
pub(crate) async fn security_headers(request: Request, next: axum::middleware::Next) -> Response {
    let mut response = next.run(request).await;
    let status = response.status();
    if status.is_informational() {
        return response;
    }
    let isolated_share = response
        .extensions()
        .get::<IsolatedShareResponse>()
        .is_some();
    let is_grpc = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("application/grpc"));
    let headers = response.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    if isolated_share {
        headers
            .entry(header::X_FRAME_OPTIONS)
            .or_insert(HeaderValue::from_static("SAMEORIGIN"));
    } else {
        headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    }
    if !is_grpc {
        if status.is_client_error() || status.is_server_error() {
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        } else {
            headers
                .entry(header::CACHE_CONTROL)
                .or_insert(HeaderValue::from_static("no-store"));
        }
    }
    response
}

async fn erasure_scope(
    State(relay): State<Relay>,
    request: Request,
    next: axum::middleware::Next,
) -> Response {
    in_erasure_scope(&relay, request, |request| next.run(request)).await
}

/// Runs `handle`, which may hold the accounts it acts for or on, and answers
/// for it when one of them is erased meanwhile ([`crate::erasure`]).
async fn in_erasure_scope<F>(
    relay: &Relay,
    request: Request,
    handle: impl FnOnce(Request) -> F,
) -> Response
where
    F: std::future::Future<Output = Response>,
{
    let json = is_json_api_path(request.uri().path());
    let mut asked = HeaderMap::new();
    if let Some(v) = request.headers().get(header::CONTENT_TYPE) {
        asked.insert(header::CONTENT_TYPE, v.clone());
    }
    let (status, code, message) = match relay.erasures.run(handle(request)).await {
        Ok(response) => return response,
        Err(crate::erasure::Holds::Caller) => (
            StatusCode::UNAUTHORIZED,
            GrpcCode::Unauthenticated,
            crate::erasure::ERASED,
        ),
        // The caller's own sign-in is fine: only the computer is gone.
        Err(crate::erasure::Holds::Owner) => (
            StatusCode::NOT_FOUND,
            GrpcCode::NotFound,
            "no such computer",
        ),
    };
    if json {
        crate::api::error(status, message)
    } else {
        refuse(&asked, status, code, message)
    }
}

/// The refusal of a connected chat ([`crate::connector::confine`]), in the form
/// the route it asked for answers in.
pub(crate) fn refuse_connector(uri: &Uri, headers: &HeaderMap) -> Response {
    if is_json_api_path(uri.path()) {
        return crate::api::error(StatusCode::FORBIDDEN, crate::connector::ONLY_ITS_CALL);
    }
    refuse(
        headers,
        StatusCode::FORBIDDEN,
        GrpcCode::PermissionDenied,
        crate::connector::ONLY_ITS_CALL,
    )
}

fn is_json_api_path(path: &str) -> bool {
    path == "/.well-known/jwks.json"
        || (path.starts_with("/v1/")
            && !path.starts_with("/v1/web/")
            && !path.starts_with("/v1/mesh/"))
}

/// Converts unintended plain-text or empty error responses (such as Axum
/// extractor rejections or `405 Method Not Allowed`) on JSON API routes into
/// `{"error": ...}` JSON while preserving status, headers (including `Allow`),
/// extensions, and existing JSON or HTML responses.
async fn json_api_errors(request: Request, next: axum::middleware::Next) -> Response {
    if !is_json_api_path(request.uri().path()) {
        return next.run(request).await;
    }
    let is_head = *request.method() == http::Method::HEAD;
    let response = next.run(request).await;
    let status = response.status();
    if is_head || (!status.is_client_error() && !status.is_server_error()) {
        return response;
    }
    let is_plain_or_empty = match response.headers().get(header::CONTENT_TYPE) {
        None => true,
        Some(v) => v
            .to_str()
            .ok()
            .and_then(|s| s.split(';').next())
            .is_some_and(|ct| ct.trim().eq_ignore_ascii_case("text/plain")),
    };
    if !is_plain_or_empty {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let fallback = || {
        status
            .canonical_reason()
            .unwrap_or("request failed")
            .to_owned()
    };
    let message = match axum::body::to_bytes(body, 64 * 1024).await {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            let trimmed = text.trim();
            if trimmed.is_empty() {
                fallback()
            } else {
                trimmed.to_owned()
            }
        }
        Err(_) => fallback(),
    };
    let payload = if status == StatusCode::UNAUTHORIZED {
        serde_json::json!({ "error": message, "code": "unauthenticated" })
    } else {
        serde_json::json!({ "error": message })
    };
    let bytes =
        serde_json::to_vec(&payload).unwrap_or_else(|_| b"{\"error\":\"request failed\"}".to_vec());
    parts.headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.remove(header::TRANSFER_ENCODING);
    Response::from_parts(parts, Body::from(bytes))
}

/// Counts each connection route's outcome (see `conn_metrics`).
async fn count_connections(
    State(relay): State<Relay>,
    request: Request,
    next: axum::middleware::Next,
) -> Response {
    let response = next.run(request).await;
    if let Some((kind, outcome)) = crate::conn_metrics::classify(&response) {
        relay.conns.record(kind, outcome);
    }
    response
}

/// Request headers permitted on pinned-CORS routes: account bearer tokens,
/// the enrolled device session token, and request content type.
const CORS_ALLOW_HEADERS: &str =
    "authorization, x-cua-relay-authorization, x-cua-device-session, content-type";
const CORS_MAX_AGE: &str = "600";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CorsRoute {
    Info,
    Machines,
    Devices,
    Push,
    LiveCompanion,
}

impl CorsRoute {
    fn allow_methods(self) -> &'static str {
        match self {
            Self::Info => "GET, OPTIONS",
            Self::Machines | Self::Devices => "GET, POST, PATCH, DELETE, OPTIONS",
            Self::Push => "GET, POST, PUT, PATCH, DELETE, OPTIONS",
            Self::LiveCompanion => "POST, OPTIONS",
        }
    }
}

fn cors_route(relay: &Relay, uri: &Uri, headers: &HeaderMap) -> Option<CorsRoute> {
    let on_host_subdomain = headers.get_all(header::HOST).iter().any(|h| {
        h.to_str()
            .ok()
            .is_some_and(|host| relay.host_label(host).is_some())
    }) || uri
        .authority()
        .is_some_and(|a| relay.host_label(a.as_str()).is_some());
    if !on_host_subdomain {
        let path = uri.path();
        if path == "/v1/info" {
            return Some(CorsRoute::Info);
        }
        if path == "/v1/machines" || path.starts_with("/v1/machines/") {
            return Some(CorsRoute::Machines);
        }
        if path == "/v1/devices" || path.starts_with("/v1/devices/") {
            return Some(CorsRoute::Devices);
        }
        if path == "/v1/push" || path.starts_with("/v1/push/") {
            return Some(CorsRoute::Push);
        }
    }
    let routed = route_ex(relay, uri, headers)?;
    if routed.share.is_some() {
        return None;
    }
    let forwarded_path = routed
        .forwarded
        .split('?')
        .next()
        .unwrap_or(&routed.forwarded);
    crate::phone::LIVE_COMPANION_METHODS
        .contains(&forwarded_path)
        .then_some(CorsRoute::LiveCompanion)
}

fn matched_origin<'a>(origins: &'a CorsOrigins, headers: &HeaderMap) -> Option<&'a HeaderValue> {
    let mut values = headers.get_all(header::ORIGIN).iter();
    let raw = match (values.next(), values.next()) {
        (Some(v), None) => v.to_str().ok()?,
        _ => return None,
    };
    origins.get(raw)
}

fn ensure_vary_origin(headers: &mut HeaderMap) {
    let mut parts = Vec::new();
    let mut has_origin = false;
    for value in headers.get_all(header::VARY) {
        let Ok(s) = value.to_str() else { continue };
        for item in s.split(',').map(str::trim).filter(|i| !i.is_empty()) {
            if item == "*" || item.eq_ignore_ascii_case("origin") {
                has_origin = true;
            }
            parts.push(item.to_owned());
        }
    }
    if has_origin {
        return;
    }
    if parts.is_empty() {
        headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    } else {
        parts.push("Origin".to_owned());
        if let Ok(v) = HeaderValue::from_str(&parts.join(", ")) {
            headers.insert(header::VARY, v);
        }
    }
}

/// Strict pinned CORS for the API and Cua Live companion routes when
/// `CUA_RELAY_CORS_ORIGINS` is configured. Unset: passes through untouched.
///
/// Runs inside [`share_hosts`] so share origins bypass it, and never emits
/// `Access-Control-Allow-Credentials` or wildcards. Preflights on machine
/// routes never look up the machine id, avoiding enumeration.
async fn cors(
    State(relay): State<Relay>,
    request: Request,
    next: axum::middleware::Next,
) -> Response {
    if relay.config.cors_origins.is_empty() {
        return next.run(request).await;
    }
    let Some(route) = cors_route(&relay, request.uri(), request.headers()) else {
        return next.run(request).await;
    };
    let has_origin = request.headers().contains_key(header::ORIGIN);
    let allowed = matched_origin(&relay.config.cors_origins, request.headers()).cloned();
    if *request.method() == http::Method::OPTIONS && has_origin {
        let status = if allowed.is_some() {
            StatusCode::NO_CONTENT
        } else {
            StatusCode::FORBIDDEN
        };
        let mut response = Response::new(Body::empty());
        *response.status_mut() = status;
        let h = response.headers_mut();
        h.insert(
            header::VARY,
            HeaderValue::from_static(
                "Origin, Access-Control-Request-Method, Access-Control-Request-Headers",
            ),
        );
        if let Some(origin) = allowed {
            h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
            h.insert(
                header::ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static(route.allow_methods()),
            );
            h.insert(
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                HeaderValue::from_static(CORS_ALLOW_HEADERS),
            );
            h.insert(
                header::ACCESS_CONTROL_MAX_AGE,
                HeaderValue::from_static(CORS_MAX_AGE),
            );
        }
        if route == CorsRoute::LiveCompanion {
            crate::route_marker::stamp(
                &mut response,
                crate::route_marker::RouteMarker::of_refusal(status),
            );
        }
        return response;
    }
    let mut response = next.run(request).await;
    let h = response.headers_mut();
    for name in [
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
        header::ACCESS_CONTROL_ALLOW_METHODS,
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        header::ACCESS_CONTROL_MAX_AGE,
    ] {
        h.remove(name);
    }
    ensure_vary_origin(h);
    if let Some(origin) = allowed {
        h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    }
    response
}

/// Puts the host of the request target in `Host`. An HTTP/2 client sends it
/// as `:authority`, usually without a `Host`; where a request has both, the
/// target is the one that counts (RFC 9112 3.2.2, RFC 9113 8.3.1).
async fn host_from_target(mut request: Request) -> Request {
    let host = request.uri().authority().map(|a| match a.port() {
        Some(port) => format!("{}:{port}", a.host()),
        None => a.host().to_owned(),
    });
    if let Some(host) = host.and_then(|h| HeaderValue::from_str(&h).ok()) {
        request.headers_mut().insert(header::HOST, host);
    }
    request
}

/// Share origins never fall through to the relay's own routes: every path
/// on `s<id>-<machine>.<domain>` belongs to the shared app.
async fn share_hosts(
    State(relay): State<Relay>,
    request: Request,
    next: axum::middleware::Next,
) -> Response {
    let on_share_origin = request
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|host| relay.is_share_host(host));
    if on_share_origin {
        return proxy(State(relay), request).await;
    }
    next.run(request).await
}

fn has_client_credential(
    phone: bool,
    method: &http::Method,
    uri: &Uri,
    headers: &HeaderMap,
    forwarded_path: &str,
) -> bool {
    if headers.contains_key(header::AUTHORIZATION)
        || headers.contains_key("x-cua-env-authorization")
    {
        return true;
    }
    has_forwardable_credential(phone, method, uri, headers, forwarded_path)
}

/// Whether `forwarded` is a page or asset of the machine's web viewer
/// (`/viewer`, `/viewer/...`), read with GET or HEAD. The viewer is a
/// static page that carries no secret (its ticket lives in the URL
/// fragment, which never reaches a server); everything it then does is a
/// call that needs a ticket of its own, checked by the machine and by
/// [`Relay::ticket_allowed`] here. Used while phone support is off; with it
/// on, the relay serves its own viewer page (see `viewer`).
fn viewer_page(method: &http::Method, forwarded: &str) -> bool {
    if !matches!(*method, http::Method::GET | http::Method::HEAD) {
        return false;
    }
    let path = forwarded.split('?').next().unwrap_or(forwarded);
    if path != "/viewer" && !path.starts_with("/viewer/") {
        return false;
    }
    // No path tricks into the rest of the machine.
    let lower = path.to_ascii_lowercase();
    !path.split('/').any(|seg| seg == ".." || seg == ".")
        && !lower.contains("%2e")
        && !lower.contains("%2f")
        && !lower.contains('\\')
}

/// Whether a call that carries only a viewer ticket in its header is one
/// the viewer makes: a gRPC-Web call (POST), its files, its media socket.
/// The path goes through the strict viewer allowlist first.
fn viewer_call_ok(method: &http::Method, forwarded: &str) -> bool {
    let path = forwarded.split('?').next().unwrap_or(forwarded);
    let Some(norm) = crate::viewer::normalize(path) else {
        return false;
    };
    if norm.starts_with("/cua.env.v1.") {
        // Only the calls a viewer makes: a machine bug cannot widen a ticket.
        return *method == http::Method::POST
            && crate::phone::VIEWER_GRPC_METHODS.contains(&norm.as_str());
    }
    if norm == "/files" || norm.starts_with("/files/") {
        return matches!(
            *method,
            http::Method::GET
                | http::Method::HEAD
                | http::Method::PUT
                | http::Method::POST
                | http::Method::DELETE
        );
    }
    norm == "/media" && *method == http::Method::GET
}

/// A credential that survives the relay stripping client credential
/// headers from account-machine requests: a machine-minted ticket or signed
/// URL (or the unauthenticated health probe). The machine validates it.
fn has_forwardable_credential(
    phone: bool,
    method: &http::Method,
    uri: &Uri,
    headers: &HeaderMap,
    forwarded_path: &str,
) -> bool {
    // The unauthenticated liveness probe. With phone support on it is not
    // one: whether an id is registered or online is not told to anyone
    // without a credential.
    if !phone && (forwarded_path == "/health" || forwarded_path.starts_with("/health?")) {
        return true;
    }
    let query = uri.query().unwrap_or("");
    if query
        .split('&')
        .any(|p| p.starts_with("ticket=") || p.starts_with("sig="))
    {
        return true;
    }
    // The web viewer's own calls (gRPC-Web, files, media) carry its ticket
    // in a header, which a phone's web view can set on a page's requests but
    // not an account bearer. Only a live viewer ticket, only on those calls.
    if phone {
        if crate::grants::header_ticket(headers).is_some() && viewer_call_ok(method, forwarded_path)
        {
            return true;
        }
    } else if crate::grants::header_ticket_any(headers).is_some() {
        return true;
    }
    let mut upgrades = headers.get_all(header::UPGRADE).iter();
    let single_ws_upgrade = matches!(
        (upgrades.next(), upgrades.next()),
        (Some(v), None) if v.to_str().ok().is_some_and(|s| s.trim().eq_ignore_ascii_case("websocket"))
    );
    let has_connection_upgrade = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|t| t.trim().eq_ignore_ascii_case("upgrade"));
    *method == http::Method::GET
        && single_ws_upgrade
        && has_connection_upgrade
        && headers
            .get_all(header::SEC_WEBSOCKET_PROTOCOL)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            // `rcdp.v2.ticket.` is the legacy media ticket form.
            .any(|p| crate::grants::subprotocol_ticket(p).is_some())
}

/// How long a client may take to send the headers of a request, and how long a
/// connection may stay open with no request on it.
pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// The most a request's headers may take (hyper's buffer for them).
pub const MAX_HEADER_BYTES: usize = 32 * 1024;

/// Heartbeats one computer may have open at once.
const MAX_HEARTBEATS: usize = 8;

/// What the relay's own HTTP connection to a computer buffers per client
/// stream. hyper's defaults (a 2 MiB HTTP/2 window, 1 MiB to send, 408 KiB for
/// HTTP/1.1) are for one connection shared by many requests; here each request
/// has its own, inside a tunnel stream whose window is 256 KiB, so a larger
/// window is only ever filled for a client that does not read. Smaller buffers
/// than these slow the upload of a distant client, which comes in bursts
/// (`examples/throughput.rs`).
const COMPUTER_HTTP2_WINDOW: u32 = 256 * 1024;
const COMPUTER_HTTP2_SEND_BYTES: usize = 512 * 1024;
const COMPUTER_HTTP1_BYTES: usize = 256 * 1024;

/// What waits in the relay for one HTTP/2 stream of a client whose connection
/// is full. With the computer's window and the tunnel's it stays inside
/// `process_memory::STREAM_WORST_CASE_BYTES`; hyper's default of 400 KiB does
/// not.
const CLIENT_HTTP2_SEND_BYTES: usize = 128 * 1024;
const _: () = assert!(
    (256 * 1024 + COMPUTER_HTTP2_WINDOW as usize + CLIENT_HTTP2_SEND_BYTES) as u64
        <= crate::process_memory::STREAM_WORST_CASE_BYTES * 7 / 8
);

/// How long the relay's connection to a computer may take to close once its
/// request is over, and a client to take the end of a response that is cut.
const CLOSE_WITHIN: Duration = Duration::from_secs(5);

/// How long a computer has to take what its WebSocket client sent before it
/// was gone.
const LAST_WORDS: Duration = Duration::from_secs(10);

/// Requests one client connection may have open at once. Each open stream has
/// a place in the stream budget; this bounds what is kept for those that do
/// not (the relay's own answers, the end of a response that was all handed
/// over). More than a computer carries, and than hyper's default of 200: a
/// client that reaches it waits without hearing why.
const CLIENT_HTTP2_STREAMS: u32 = 256;

/// The refusal of a client stream past what a computer's tunnel carries.
const TOO_MANY_STREAMS: &str = "too many concurrent streams for this computer";

const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-connection",
    "proxy-authenticate",
    "proxy-authorization",
    "transfer-encoding",
    "upgrade",
];

/// What ends a client stream: a cut of the account that opened it, or of the
/// other one whose ticket it was opened with.
#[derive(Clone)]
struct StreamCut {
    account: CancellationToken,
    ticket: Option<CancellationToken>,
}

impl StreamCut {
    async fn cancelled(self) {
        match self.ticket {
            Some(ticket) => tokio::select! {
                _ = self.account.cancelled() => {}
                _ = ticket.cancelled() => {}
            },
            None => self.account.cancelled().await,
        }
    }
}

struct ActiveGuard(
    Arc<Machine>,
    Option<String>,
    // Held for its Drop: the place in the stream budget.
    #[allow(dead_code)] InBudget,
    // Held for its Drop: the metered stream closes with the guard.
    #[allow(dead_code)] Option<MeterStream>,
);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
        if let Some(user) = &self.1 {
            self.0.client_leave(user);
        }
    }
}

/// Headers carrying client credentials the relay removes before forwarding
/// to an account machine (the assertion replaces them).
const CLIENT_CREDENTIAL_HEADERS: &[&str] = &[
    "authorization",
    RELAY_AUTHORIZATION_HEADER,
    "x-cua-env-authorization",
    DEVICE_SESSION_HEADER,
];

/// An account client let through: who, and how its device stands.
pub(crate) struct AccountClient {
    pub(crate) who: Identity,
    pub(crate) gate: crate::device_api::Gate,
}

/// Who a request let through to an account machine is.
#[derive(Default)]
pub(crate) struct Authorized {
    /// The call is a phone's (its enrolled device is a phone).
    pub(crate) phone: bool,
    /// The signed-in account (an account token).
    pub(crate) client: Option<AccountClient>,
    /// The account the machine-minted ticket or signed link of the request
    /// was issued to, if it carries one: its streams are cut with that
    /// account's too.
    pub(crate) ticket_user: Option<String>,
    /// When the request was authorized.
    pub(crate) at: crate::grants::Stamp,
}

/// Ids of the `machines` connected with a static relay token that derive
/// share label `label`.
fn static_ids_with_label<'a>(
    machines: &'a HashMap<String, Arc<Machine>>,
    label: &str,
) -> Vec<&'a str> {
    machines
        .iter()
        .filter(|(id, m)| {
            matches!(m.registrant, Registrant::Static(_))
                && crate::share_web::derived_label(id).as_deref() == Some(label)
        })
        .map(|(id, _)| id.as_str())
        .collect()
}

/// A machine nobody owns or shares, standing in for an id that does not exist
/// so that asking about it is answered like asking about someone else's.
fn absent_machine(id: &str) -> MachineRecord {
    serde_json::from_value(serde_json::json!({
        "id": id, "name": "", "owner": {"id": ""}, "token_sha256": "",
    }))
    .expect("an empty machine record")
}

#[allow(clippy::result_large_err)]
/// Authorizes a client request for an account machine and rewrites its
/// credentials. Returns the account client to record in presence (none for
/// machine-minted tickets and signed URLs).
async fn authorize_account_client(
    relay: &Relay,
    id: &str,
    request: &mut Request,
    forwarded: &str,
    device_session: Option<&str>,
    share_session: Option<Identity>,
) -> Result<Authorized, Response> {
    // Taken before the role is computed: a revoke racing this request
    // counts as later (see `Grants::record`).
    let authorized_at = relay.grants.authorize_stamp();
    let headers = request.headers();
    let record = match relay.directory.get(id) {
        Some(record) => Some(record),
        // An id nobody registered: the same answers as a machine of someone
        // else's that is not shared with the caller (401 without a valid
        // token, 403 with one), so a caller cannot find out which ids exist.
        None if relay.config.push.is_some() => Some(absent_machine(id)),
        None => None,
    };
    let Some(mut record) = record else {
        return Err(refuse(
            headers,
            StatusCode::BAD_GATEWAY,
            GrpcCode::Unavailable,
            format!("computer {id:?} is not registered"),
        ));
    };
    let is_health = forwarded == "/health" || forwarded.starts_with("/health?");
    let identity = match (account_token(headers), &relay.config.oidc) {
        // A signed-in browser on a private share origin: the relay verified
        // its cookie already (machine, share and host bound).
        _ if share_session.is_some() => share_session.clone(),
        (Some(token), Some(oidc)) => match relay.account_for_token(oidc, token).await {
            Ok(identity) => Some(identity),
            // A ticket next to the token does not stand in for it when its
            // account was erased.
            Err(e)
                if e.reason == Reason::AccountErased
                    || !has_forwardable_credential(
                        relay.config.push.is_some(),
                        request.method(),
                        request.uri(),
                        headers,
                        forwarded,
                    ) =>
            {
                auth_log::rejected(headers, Route::Proxy, e.reason, Some(&e.facts));
                return Err(refuse(
                    headers,
                    StatusCode::UNAUTHORIZED,
                    GrpcCode::Unauthenticated,
                    e.client_message(),
                ));
            }
            Err(_) => None,
        },
        _ => None,
    };
    // Nobody registered it, or its owner's account is being erased, or was
    // since the lookup: the same answers for each. An erasure removes the
    // record before it disconnects the computer, so one without a record may
    // still be connected.
    let absent = record.owner.id.is_empty() || !relay.hold_owner(&record);
    if absent {
        if relay.config.push.is_none() {
            return Err(refuse(
                headers,
                StatusCode::BAD_GATEWAY,
                GrpcCode::Unavailable,
                format!("computer {id:?} is not registered"),
            ));
        }
        // A thread call is refused as on a computer that is not shared with
        // the caller and does not provide the Space, even when the Space's
        // record still names this one: nothing is granted or written here.
        if let Some(who) = &identity {
            return Err(match thread_grant(relay, id, forwarded, headers, who) {
                ThreadGrant::NotAsked => refuse(
                    headers,
                    StatusCode::FORBIDDEN,
                    GrpcCode::PermissionDenied,
                    "this computer is not shared with your account",
                ),
                ThreadGrant::Refused(message) => refuse_as(
                    headers,
                    StatusCode::FORBIDDEN,
                    GrpcCode::PermissionDenied,
                    message,
                    &[("kind", THREAD_GRANT_REFUSED)],
                ),
                ThreadGrant::Granted { space, .. } => refuse_as(
                    headers,
                    StatusCode::FORBIDDEN,
                    GrpcCode::PermissionDenied,
                    format!("relay:{space} is not a Space this computer provides"),
                    &[("kind", THREAD_GRANT_REFUSED)],
                ),
            });
        }
        record = absent_machine(id);
    }
    if !record.sharing && !is_health {
        return Err(refuse(
            headers,
            StatusCode::FORBIDDEN,
            GrpcCode::PermissionDenied,
            "the host stopped sharing this computer",
        ));
    }
    // A Space whose computer was removed from the account is kept but
    // refused. Someone it is not shared with gets the usual refusal below,
    // so this does not tell them it exists.
    if relay.directory.is_detached(&record)
        && identity
            .as_ref()
            .is_none_or(|who| relay.machine_role(&record, who).is_some())
    {
        return Err(refuse(
            headers,
            StatusCode::FORBIDDEN,
            GrpcCode::PermissionDenied,
            crate::api::DETACHED_MESSAGE,
        ));
    }
    let mut phone_call = false;
    let mut ticket_phone = false;
    let mut gate = None;
    let mut ticket_user = None;
    // A signed file link names the account it was signed for: refused when
    // that account's access changed since, whoever presents it.
    let link = match crate::grants::parse_link(forwarded) {
        Ok(link) => link,
        Err(why) => {
            return Err(refuse(
                headers,
                StatusCode::BAD_REQUEST,
                GrpcCode::InvalidArgument,
                why,
            ))
        }
    };
    if let Some(link) = &link {
        if !relay.link_allowed(id, &record, link) {
            auth_log::rejected(headers, Route::Proxy, Reason::TicketRevoked, None);
            return Err(refuse(
                headers,
                StatusCode::FORBIDDEN,
                GrpcCode::PermissionDenied,
                crate::grants::LINK_REVOKED,
            ));
        }
    }
    // Refuses tickets that were revoked, and notes whose the others are.
    let mut check_tickets = |tickets: Vec<crate::grants::TicketInfo>| {
        for ticket in tickets {
            if !relay.ticket_allowed(id, &record, &ticket) {
                auth_log::rejected(headers, Route::Proxy, Reason::TicketRevoked, None);
                return Err(refuse(
                    headers,
                    StatusCode::FORBIDDEN,
                    GrpcCode::PermissionDenied,
                    crate::grants::TICKET_REVOKED,
                ));
            }
            if ticket
                .device
                .as_deref()
                .is_some_and(|d| relay.devices.is_phone(d))
            {
                ticket_phone = true;
            }
            if !ticket.user.is_empty() {
                ticket_user = Some(ticket.user);
            }
        }
        // A transfer over a link is its account's: a revoke cuts it.
        if let Some(link) = link.as_ref().filter(|l| !l.user.is_empty()) {
            ticket_user = Some(link.user.clone());
        }
        Ok(())
    };
    let too_many_tickets = || {
        refuse(
            headers,
            StatusCode::BAD_REQUEST,
            GrpcCode::InvalidArgument,
            "request must carry at most one ticket",
        )
    };
    let assertion = match &identity {
        Some(who) => {
            use crate::org_access::{OrgDecision, TeamsSource};
            let source = relay.org.source();
            // Team-only sharing: a direct share is asked about before it is
            // used (the answer is cached; fail closed when the API is down
            // and the person was never asked about).
            let mut personal = record.role_of(who).is_some();
            if personal && relay.org.team_only_sharing() && record.owner.id != who.account {
                match relay
                    .org
                    .share_check(&record.owner.id, &crate::team_sharing::who_keys(who))
                    .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => personal = false,
                    Err(e) => {
                        tracing::warn!(machine = id, error = %e, "shared access refused: the Spaces API is unavailable");
                        return Err(refuse(
                            headers,
                            StatusCode::SERVICE_UNAVAILABLE,
                            GrpcCode::Unavailable,
                            "sharing cannot be checked right now; try again in a minute",
                        ));
                    }
                }
            }
            // The account token alone is not enough: the client device must
            // be enrolled (after the migration grace period).
            // A share session has no enrolled device behind it, by design
            // (see `share_web`): only that cookie, only on a share origin.
            let device_gate = if share_session.is_some() {
                Ok(crate::device_api::Gate::Off)
            } else {
                crate::device_api::gate(relay, device_session, who)
            };
            // The organization path (shadow / org): asked here, so the
            // synchronous re-checks find its answer cached.
            let org = if source.evaluates_orgs() && !personal {
                let device = device_gate.as_ref().ok().and_then(|g| g.device());
                let required = matches!(&device_gate, Ok(g) if *g != crate::device_api::Gate::Off);
                Some(
                    relay
                        .org
                        .decide(&who.user, &record.owner.id, &who.orgs, id, device, required)
                        .await,
                )
            } else {
                None
            };
            let shadow = |file: bool| {
                if let (TeamsSource::Shadow, Some(o)) = (source, &org) {
                    relay.org.shadow("open", &who.user, id, file, o);
                }
            };
            if source == TeamsSource::Org && !personal {
                match &org {
                    Some(OrgDecision::Granted { .. }) => {}
                    Some(OrgDecision::DeviceRefused { message, .. }) => {
                        return Err(refuse(
                            headers,
                            StatusCode::FORBIDDEN,
                            GrpcCode::PermissionDenied,
                            message.clone(),
                        ))
                    }
                    Some(OrgDecision::Unavailable(e)) => {
                        tracing::warn!(machine = id, error = %e, "team access refused: the Spaces API is unavailable");
                        return Err(refuse(
                            headers,
                            StatusCode::SERVICE_UNAVAILABLE,
                            GrpcCode::Unavailable,
                            "team access cannot be checked right now; try again in a minute",
                        ));
                    }
                    _ => {}
                }
            }
            // Not shared with them: a person a Space this computer provides
            // is shared with reaches that Space's thread here, and nothing
            // else ([`thread_grant`]).
            let (role, teams, thread_space) = match relay.machine_role(&record, who) {
                Some((role, teams)) => (role, teams, None),
                None => match thread_grant(relay, id, forwarded, headers, who) {
                    ThreadGrant::NotAsked => {
                        shadow(false);
                        return Err(refuse(
                            headers,
                            StatusCode::FORBIDDEN,
                            GrpcCode::PermissionDenied,
                            "this computer is not shared with your account",
                        ));
                    }
                    ThreadGrant::Refused(message) => {
                        shadow(false);
                        return Err(refuse_as(
                            headers,
                            StatusCode::FORBIDDEN,
                            GrpcCode::PermissionDenied,
                            message,
                            &[("kind", THREAD_GRANT_REFUSED)],
                        ));
                    }
                    ThreadGrant::Granted { space, role, teams } => (role, teams, Some(space)),
                },
            };
            // The assertion takes the place of the credential headers only. The
            // machine lets a ticket in for what it says, so a sign-in does not
            // carry one past its revoke. Checked before this request is
            // recorded, which would hide a change not acted on yet. A shared
            // app may have a `ticket` parameter of its own: that is no ticket.
            let tickets: Vec<_> = crate::grants::side_channel_tickets(request.uri(), headers)
                .iter()
                .filter_map(|t| crate::grants::parse_ticket(t))
                .collect();
            if tickets.len() + usize::from(link.is_some()) > 1 {
                return Err(too_many_tickets());
            }
            check_tickets(tickets)?;
            match device_gate {
                Ok(g) => {
                    // Through a team, the device also needs the team's
                    // approval (a relay without device enrollment has no
                    // devices to approve). With organizations the API's
                    // answer already covered it.
                    if !teams.is_empty() && source != TeamsSource::Org {
                        let team = if g == crate::device_api::Gate::Off {
                            teams[0].clone()
                        } else {
                            match relay.teams.check_device_any(&teams, who, g.device(), id) {
                                (team, crate::teams::DeviceCheck::Approved) => team,
                                (_, crate::teams::DeviceCheck::Refused(message)) => {
                                    shadow(false);
                                    return Err(refuse(
                                        headers,
                                        StatusCode::FORBIDDEN,
                                        GrpcCode::PermissionDenied,
                                        message,
                                    ));
                                }
                            }
                        };
                        shadow(true);
                        relay.teams.record_open(&team, who, g.device(), id);
                    } else if !personal {
                        shadow(false);
                    }
                    crate::device_api::record_access(relay, &g, who, &record, role);
                    // A thread grant mints nothing on the machine that
                    // outlives it (its calls are limited there).
                    if thread_space.is_none() {
                        relay.grants.record(id, who, role, authorized_at);
                    }
                    gate = Some(g);
                }
                Err(message) => {
                    return Err(refuse(
                        headers,
                        StatusCode::FORBIDDEN,
                        GrpcCode::PermissionDenied,
                        message,
                    ))
                }
            }
            // A phone is a smaller kind of device: only the calls on its list
            // are forwarded, and the machine is told it is a phone (it decides
            // about the desktop). A relay without phone support never gets
            // here with a phone (the device gate refuses it).
            let phone_device = gate
                .as_ref()
                .and_then(|g| g.device())
                .filter(|d| relay.devices.is_phone(d))
                .map(str::to_owned);
            if let Some(dev) = &phone_device {
                if crate::phone::classify(request.method(), forwarded)
                    == crate::phone::PhonePath::Refused
                {
                    // Seen by the account: an attack or an app bug, both worth
                    // knowing (once per method and phone every ten minutes, so
                    // a loop cannot push older events out of the log).
                    let what = forwarded.split('?').next().unwrap_or(forwarded);
                    let what: String = what.chars().take(120).collect();
                    relay.devices.audit_throttled(
                        &format!("mobile_denied:{dev}:{what}"),
                        &who.account,
                        crate::devices::AuditEvent::new("mobile_denied")
                            .device(Some(dev.as_str()))
                            .machine(id)
                            .detail(what),
                    );
                    return Err(refuse(
                        headers,
                        StatusCode::FORBIDDEN,
                        GrpcCode::PermissionDenied,
                        "a phone cannot make this call",
                    ));
                }
                // A computer that does not say it serves phones (Cua Spaces from
                // before phones) would take a phone for a computer and do what
                // it asked: it is sent nothing of a phone's.
                let old = relay
                    .machines
                    .lock()
                    .expect("machines")
                    .get(id)
                    .is_some_and(|m| !m.phone_support);
                if old {
                    relay.devices.audit_throttled(
                        &format!("mobile_old_machine:{dev}:{id}"),
                        &who.account,
                        crate::devices::AuditEvent::new("mobile_denied")
                            .device(Some(dev.as_str()))
                            .machine(id)
                            .detail("computer without phone support"),
                    );
                    return Err(refuse(
                        headers,
                        StatusCode::FORBIDDEN,
                        GrpcCode::PermissionDenied,
                        PHONE_OLD_COMPUTER,
                    ));
                }
            }
            phone_call = phone_device.is_some();
            let now = assertion::now_secs();
            let claims = AssertionClaims {
                iss: relay.public_url(headers),
                aud: id.to_owned(),
                sub: who.user.clone(),
                acct: who.account.clone(),
                email: who.email.clone(),
                name: who.name.clone(),
                mid: id.to_owned(),
                // A thread grant's role is one no machine that predates it
                // accepts (it refuses the call); its share role rides in
                // `space_role`.
                role: if thread_space.is_some() {
                    assertion::THREAD_ROLE.to_owned()
                } else {
                    role.as_str().to_owned()
                },
                scope: "env".into(),
                iat: now,
                exp: now + assertion::MAX_ASSERTION_TTL_SECS,
                jti: uuid::Uuid::new_v4().simple().to_string(),
                teams: teams.clone(),
                space_role: thread_space.as_ref().map(|_| role.as_str().to_owned()),
                space: thread_space,
                // The enrolled device behind the call (the host attributes and
                // binds tickets by it), and, for a phone, its class.
                dev: gate.as_ref().and_then(|g| g.device()).map(str::to_owned),
                dcls: phone_device
                    .as_ref()
                    .map(|_| crate::phone::CLASS_MOBILE.to_owned()),
                client: None,
                auth_time: who.auth_time,
            };
            Some(relay.key.sign(&claims))
        }
        // Tickets and signed URLs were minted by the machine for an
        // authorized caller; the machine validates them itself.
        // (Credential headers are stripped below, so they do not count.)
        // A ticket names the account it was minted for: refused when that
        // account's access was revoked after it may have been minted
        // (CUA-1416).
        None if has_forwardable_credential(
            relay.config.push.is_some(),
            request.method(),
            request.uri(),
            headers,
            forwarded,
        ) || (relay.config.push.is_none() && viewer_page(request.method(), forwarded)) =>
        {
            let tickets = crate::grants::tickets_in(request.uri(), headers);
            if tickets.len() + usize::from(link.is_some()) > 1 {
                return Err(too_many_tickets());
            }
            check_tickets(
                tickets
                    .iter()
                    .filter_map(|t| crate::grants::parse_ticket(t))
                    .collect(),
            )?;
            None
        }
        None => {
            auth_log::rejected(headers, Route::Proxy, Reason::MissingToken, None);
            // A viewer ticket on a call a viewer does not make: the answer does not depend on the id, and it
            // says what is wrong (a ticket only lets someone look), as PermissionDenied.
            if relay.config.push.is_some() && crate::grants::header_ticket(headers).is_some() {
                return Err(refuse(
                    headers,
                    StatusCode::FORBIDDEN,
                    GrpcCode::PermissionDenied,
                    "this ticket only lets you look: sign in to do more",
                ));
            }
            return Err(refuse(
                headers,
                StatusCode::UNAUTHORIZED,
                GrpcCode::Unauthenticated,
                "sign in: this computer accepts cua.ai account tokens",
            ));
        }
    };
    // A ticket gets this far for an absent computer too. It may still be
    // connected, but nothing is forwarded to it any more.
    if absent {
        return Err(refuse_offline(headers, id));
    }
    let headers = request.headers_mut();
    // A viewer's own ticket is the credential of a call that carries no
    // account (the relay checked it above); the machine validates it, so it
    // is forwarded. With an account, the relay's assertion replaces it.
    let viewer_ticket = if assertion.is_none() {
        if relay.config.push.is_some() {
            crate::grants::header_ticket(headers)
        } else {
            crate::grants::header_ticket_any(headers)
        }
    } else {
        None
    };
    for name in CLIENT_CREDENTIAL_HEADERS {
        headers.remove(*name);
    }
    if let Some(t) = viewer_ticket {
        if let Ok(value) = HeaderValue::from_str(&format!("Bearer {t}")) {
            headers.insert(crate::grants::VIEWER_TICKET_HEADER, value);
        }
    }
    if let Some(assertion) = assertion {
        if let Ok(value) = HeaderValue::from_str(&assertion) {
            headers.insert(ASSERTION_HEADER, value);
        }
    }
    Ok(Authorized {
        phone: phone_call || ticket_phone,
        client: identity
            .zip(gate)
            .map(|(who, gate)| AccountClient { who, gate }),
        ticket_user,
        at: authorized_at,
    })
}

/// Authorizes the call of a connected chat ([`crate::connector`]) and puts the
/// relay's assertion in place of its token. Only on a Cua Live computer its
/// account owns ([`crate::connector::may_reach`]): every other computer,
/// registered or not, gets one and the same answer. No enrolled device stands
/// behind the call; the computer's owner lets chats in on the computer itself.
#[allow(clippy::result_large_err)]
async fn authorize_connector(
    relay: &Relay,
    id: &str,
    account_machine: bool,
    request: &mut Request,
) -> Result<Authorized, Response> {
    let authorized_at = relay.grants.authorize_stamp();
    let headers = request.headers();
    let forbidden = |message: &str| {
        refuse(
            headers,
            StatusCode::FORBIDDEN,
            GrpcCode::PermissionDenied,
            message,
        )
    };
    let (who, client) = crate::connector::caller(relay, headers, Route::Proxy)
        .await
        .map_err(|(status, message)| {
            let code = if status == StatusCode::UNAUTHORIZED {
                GrpcCode::Unauthenticated
            } else {
                GrpcCode::PermissionDenied
            };
            refuse(headers, status, code, message)
        })?;
    let record = relay
        .machine_record(id)
        .filter(|r| account_machine && crate::connector::may_reach(&who, r))
        .ok_or_else(|| forbidden("this is not a Cua Live computer of your account"))?;
    if !record.sharing {
        return Err(forbidden("the host stopped sharing this computer"));
    }
    if relay.directory.is_detached(&record) {
        return Err(forbidden(crate::api::DETACHED_MESSAGE));
    }
    relay.devices.audit_throttled(
        &format!("connector:{}:{}:{id}", who.account, client.as_str()),
        &who.account,
        crate::devices::AuditEvent::new("machine_access")
            .machine(id)
            .detail(format!(
                "{} {}",
                crate::connector::CLASS_CONNECTOR,
                client.as_str()
            )),
    );
    let now = assertion::now_secs();
    let signed = relay.key.sign(&AssertionClaims {
        iss: relay.public_url(headers),
        aud: id.to_owned(),
        sub: who.user.clone(),
        acct: who.account.clone(),
        email: who.email.clone(),
        name: who.name.clone(),
        mid: id.to_owned(),
        role: crate::directory::Role::Owner.as_str().to_owned(),
        scope: "env".into(),
        iat: now,
        exp: now + assertion::MAX_ASSERTION_TTL_SECS,
        jti: uuid::Uuid::new_v4().simple().to_string(),
        teams: Vec::new(),
        space: None,
        space_role: None,
        dev: None,
        dcls: Some(crate::connector::CLASS_CONNECTOR.to_owned()),
        client: Some(client.as_str().to_owned()),
        auth_time: None,
    });
    let signed = HeaderValue::from_str(&signed).expect("a JWT is a header value");
    let headers = request.headers_mut();
    for name in CLIENT_CREDENTIAL_HEADERS {
        headers.remove(*name);
    }
    headers.insert(ASSERTION_HEADER, signed);
    Ok(Authorized {
        phone: false,
        client: Some(AccountClient {
            who,
            gate: crate::device_api::Gate::Off,
        }),
        ticket_user: None,
        at: authorized_at,
    })
}

/// What a phone is told when the computer it asks runs Cua Spaces from before phones.
pub const PHONE_OLD_COMPUTER: &str =
    "this computer needs the latest Cua Spaces to be used from a phone: update it";

/// Asks a machine for the thread of a Space it provides (its relay
/// machine id; `relay:` optional), on behalf of a person that Space is
/// shared with but the machine is not.
pub const THREAD_SPACE_HEADER: &str = "x-cua-thread-space";

/// What a thread grant reaches on the machine: the thread call and the
/// capability probe a client makes first.
pub const THREAD_GRANT_PATHS: &[&str] = &[
    "/cua.env.v1.HostThreadService/CallThreadTool",
    "/cua.env.v1.SystemService/GetCapabilities",
    "/cua.env.v1.SystemService/Health",
];

/// [`thread_grant`]'s answer.
enum ThreadGrant {
    /// No [`THREAD_SPACE_HEADER`]: not a thread call.
    NotAsked,
    /// Asked, and refused, saying why.
    Refused(String),
    /// The person's role on the Space (`Viewer` or `Shared`; owning the
    /// Space counts as `Shared`), and the teams it came through.
    Granted {
        space: String,
        role: crate::directory::Role,
        teams: Vec<String>,
    },
}

/// A person machine `host` is not shared with may reach the thread of a
/// Space it provides when that Space is shared with them: only
/// [`THREAD_GRANT_PATHS`], only that Space (the machine and its daemon
/// check both again), with the Space's role. Read from the directory on
/// every call, so revoking the Space's share ends it at once.
fn thread_grant(
    relay: &Relay,
    host: &str,
    forwarded: &str,
    headers: &HeaderMap,
    who: &crate::oidc::Identity,
) -> ThreadGrant {
    let Some(asked) = headers
        .get(THREAD_SPACE_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return ThreadGrant::NotAsked;
    };
    let space = asked.strip_prefix("relay:").unwrap_or(asked);
    let path = forwarded.split('?').next().unwrap_or(forwarded);
    if !THREAD_GRANT_PATHS.contains(&path) {
        return ThreadGrant::Refused(format!(
            "this computer is not shared with your account; relay:{space} being shared with \
             you reaches only its thread here, not {path}"
        ));
    }
    let not_shared = || {
        ThreadGrant::Refused(format!(
            "relay:{space} is not shared with your account, so its thread is not either"
        ))
    };
    // The Space's owner need not be the computer's: theirs is held too.
    let Some(record) = relay.machine_record(space) else {
        return not_shared();
    };
    if record.host.as_deref() != Some(host) {
        return ThreadGrant::Refused(format!(
            "relay:{space} is not a Space this computer provides"
        ));
    }
    if !record.sharing {
        return ThreadGrant::Refused(format!("relay:{space} stopped sharing"));
    }
    use crate::directory::Role;
    match relay.machine_role(&record, who) {
        Some((role, teams)) => ThreadGrant::Granted {
            space: space.to_owned(),
            role: if role == Role::Viewer {
                Role::Viewer
            } else {
                Role::Shared
            },
            teams,
        },
        None => not_shared(),
    }
}

async fn proxy(State(relay): State<Relay>, request: Request) -> Response {
    let mut response = in_erasure_scope(&relay, request, |request| {
        proxy_inner(State(relay.clone()), request)
    })
    .await;
    response
        .extensions_mut()
        .insert(crate::conn_metrics::Kind::Client);
    // The probe contract (`x-cua-relay-route`, src/route_marker.rs).
    crate::route_marker::stamp_client_route(&mut response);
    response
}

async fn proxy_inner(State(relay): State<Relay>, mut request: Request) -> Response {
    if let Some(location) = legacy_share_redirect(&relay, request.uri(), request.headers()) {
        let mut response = Response::new(axum::body::Body::empty());
        *response.status_mut() = StatusCode::PERMANENT_REDIRECT;
        if let Ok(v) = HeaderValue::from_str(&location) {
            response.headers_mut().insert(header::LOCATION, v);
        }
        response.headers_mut().insert(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        );
        response
            .extensions_mut()
            .insert(crate::conn_metrics::Uncounted);
        return response;
    }
    let Some(Routed {
        id,
        forwarded,
        prefix,
        share,
    }) = route_ex(&relay, request.uri(), request.headers())
    else {
        let message = match &relay.config.host_domain {
            Some(domain) => format!("use <computer-id>.{domain}/…"),
            None => "use /m/<computer-id>/…".to_owned(),
        };
        // Not a computer route (stray paths, scanners): not a connection.
        let mut response = refuse(
            request.headers(),
            StatusCode::NOT_FOUND,
            GrpcCode::NotFound,
            message,
        );
        response
            .extensions_mut()
            .insert(crate::conn_metrics::Uncounted);
        return response;
    };
    // The viewer's static page and its calls' preflights, for a request that
    // carries no credential: the relay answers them itself, the same for
    // every machine id (see `viewer`).
    if share.is_none()
        && relay.config.push.is_some()
        && relay.config.oidc.is_some()
        && !crate::viewer::carries_credential(request.headers(), request.uri().query())
    {
        if let Some(kind) = crate::viewer::classify(request.method(), &forwarded) {
            let client = client_ip(&relay.config.trusted_proxies, &request);
            let mut response = match relay.viewer_limits().take(&client) {
                Ok(()) => crate::viewer::respond(kind, *request.method() == http::Method::HEAD),
                Err(wait) => {
                    let mut r = text(
                        StatusCode::TOO_MANY_REQUESTS,
                        "too many requests; slow down",
                    );
                    if let Ok(v) =
                        HeaderValue::from_str(&wait.as_secs().saturating_add(1).to_string())
                    {
                        r.headers_mut().insert(header::RETRY_AFTER, v);
                    }
                    r
                }
            };
            response
                .extensions_mut()
                .insert(crate::conn_metrics::Uncounted);
            return response;
        }
    }
    use crate::share_web::{Cookie, ShareKind};
    // The session endpoint of a private share origin: trades a login code
    // for the share's cookie (never forwarded to the machine).
    if let Some(sh) = &share {
        if sh.isolated
            && sh.kind == ShareKind::Private
            && request.uri().path() == crate::share_web::SESSION_PATH
        {
            let mut response = crate::share_web::session(&relay, &request);
            response
                .extensions_mut()
                .insert(crate::conn_metrics::Uncounted);
            return response;
        }
    }
    // Only the relay mints assertions; device sessions are for the relay
    // alone and never reach a machine.
    request.headers_mut().remove(ASSERTION_HEADER);
    request.headers_mut().remove("x-cua-share-caller");
    // The headers the relay itself sets on a machine's connect response are
    // never a client's to send (inert today; a later change must not be able
    // to trust them).
    if relay.config.push.is_some() {
        request.headers_mut().remove(assertion::OWNER_HEADER);
        request.headers_mut().remove(assertion::JWKS_HEADER);
    }
    let device_session = request.headers_mut().remove(DEVICE_SESSION_HEADER);
    let machine = relay.machines.lock().expect("machines").get(&id).cloned();
    let account_machine = matches!(
        machine.as_ref().map(|m| &m.registrant),
        Some(Registrant::Account(_))
    ) || (machine.is_none() && relay.directory.get(&id).is_some())
        // With phone support on, an id nobody knows is answered as a machine
        // that is not shared with the caller (see `authorize_account_client`),
        // so a caller cannot tell which ids exist.
        || (machine.is_none()
            && share.is_none()
            && relay.config.push.is_some()
            && relay.config.oidc.is_some());
    // Share links (`/share/…` on an account machine): public ones carry
    // their own credential (the token), private ones are signed in with a
    // bearer token or, on their own origin, the share cookie.
    let mut session_identity = None;
    let mut public_share = false;
    // A share edge (TCP shares in the user's own cloud): its one computer is
    // the user's daemon, joined with the edge's token; public shares only.
    let edge = relay.tcp.as_ref().is_some_and(|t| t.config().edge);
    if let Some(sh) = &share {
        if !account_machine && !(edge && sh.kind == ShareKind::Public) {
            return refuse(
                request.headers(),
                StatusCode::NOT_FOUND,
                GrpcCode::NotFound,
                "not found",
            );
        }
        // What the app and the machine see of where they are served.
        let scheme = relay.share_scheme(request.headers());
        let cookie = if sh.isolated && sh.kind == ShareKind::Private {
            relay.share_cookie(request.headers(), &id, &sh.sid, &sh.host)
        } else {
            Cookie::Absent
        };
        let nav = crate::share_web::is_page_navigation(request.method(), request.headers());
        crate::share_web::strip_session_cookie(request.headers_mut());
        let headers = request.headers_mut();
        headers.remove("x-forwarded-host");
        headers.remove("x-forwarded-proto");
        if let Ok(v) = HeaderValue::from_str(&sh.host) {
            headers.insert("x-forwarded-host", v);
        }
        headers.insert("x-forwarded-proto", HeaderValue::from_static(scheme));
        match sh.kind {
            ShareKind::Public => {
                public_share = true;
                // The token is the credential: whatever else the client
                // sent is not for the app.
                for name in CLIENT_CREDENTIAL_HEADERS {
                    headers.remove(*name);
                }
                let record = relay.machine_record(&id);
                if !edge && !record.is_some_and(|r| r.sharing) {
                    return refuse(
                        request.headers(),
                        StatusCode::FORBIDDEN,
                        GrpcCode::PermissionDenied,
                        "the host stopped sharing this machine",
                    );
                }
                let client = client_ip(&relay.config.trusted_proxies, &request);
                if let Err(wait) = relay.share_rate_limit(&client, &id) {
                    auth_log::share_event("public_rate_limited", "429");
                    let mut response = refuse(
                        request.headers(),
                        StatusCode::TOO_MANY_REQUESTS,
                        GrpcCode::ResourceExhausted,
                        "too many requests to this link; slow down",
                    );
                    if let Ok(v) =
                        HeaderValue::from_str(&wait.as_secs().saturating_add(1).to_string())
                    {
                        response.headers_mut().insert(header::RETRY_AFTER, v);
                    }
                    return response;
                }
            }
            ShareKind::Private => match &cookie {
                Cookie::Valid(who) if account_token(request.headers()).is_none() => {
                    session_identity = Some(who.clone());
                }
                Cookie::Valid(_) | Cookie::Absent | Cookie::Invalid => {
                    let credential = account_token(request.headers()).is_some();
                    if !credential && sh.isolated && nav && relay.share_web_enabled() {
                        if matches!(cookie, Cookie::Invalid) {
                            auth_log::share_event("web_session_refused", "cookie_invalid");
                        }
                        let original = format!(
                            "{scheme}://{}{}",
                            sh.host,
                            request
                                .uri()
                                .path_and_query()
                                .map(|p| p.as_str())
                                .unwrap_or("/")
                        );
                        let mut response = relay.share_login_redirect(&original);
                        response
                            .extensions_mut()
                            .insert(crate::conn_metrics::Uncounted);
                        return response;
                    }
                }
            },
        }
    }
    // A call that carries only a viewer ticket: its address is held to the
    // number of tickets machines refuse (a guessed or stale ticket costs the
    // machine a signature check, so the relay stops forwarding them).
    let ticket_client = (account_machine
        && relay.config.push.is_some()
        && !public_share
        && account_token(request.headers()).is_none()
        // A ticket in a header, the query (`ticket=`, `sig=`) or a WebSocket
        // subprotocol: one account of failures per client and machine.
        && (!crate::grants::tickets_in(request.uri(), request.headers()).is_empty()
            || request.uri().query().is_some_and(|q| q.split('&').any(|p| p.starts_with("sig=")))))
    .then(|| {
        crate::viewer::ticket_client(&client_ip(&relay.config.trusted_proxies, &request), &id)
    });
    if let Some(client) = &ticket_client {
        if let Some(wait) = relay.viewer_limits().ticket_blocked(client) {
            let mut r = refuse(
                request.headers(),
                StatusCode::TOO_MANY_REQUESTS,
                GrpcCode::ResourceExhausted,
                "too many refused tickets; try again later",
            );
            if let Ok(v) = HeaderValue::from_str(&wait.as_secs().saturating_add(1).to_string()) {
                r.headers_mut().insert(header::RETRY_AFTER, v);
            }
            return r;
        }
    }
    let mut identity = None;
    let mut phone_call = false;
    let mut ticket_user = None;
    let mut authorized_at = crate::grants::Stamp::default();
    let mut grace = false;
    if crate::connector::is_connector_path(&forwarded) {
        // Nobody but a connected chat, whatever the computer and the caller
        // (including public or private share links).
        if share.is_some() || !crate::connector::presents_connector(request.headers()) {
            return refuse(
                request.headers(),
                StatusCode::FORBIDDEN,
                GrpcCode::PermissionDenied,
                crate::connector::ONLY_FOR_CHATS,
            );
        }
        match authorize_connector(&relay, &id, account_machine, &mut request).await {
            Ok(authorized) => {
                identity = authorized.client.map(|c| c.who);
                authorized_at = authorized.at;
            }
            Err(response) => return response,
        }
    } else if public_share {
        // Anonymous by design: no identity, no assertion.
    } else if account_machine {
        let session = device_session.as_ref().and_then(|v| v.to_str().ok());
        match authorize_account_client(
            &relay,
            &id,
            &mut request,
            &forwarded,
            session,
            session_identity,
        )
        .await
        {
            Ok(authorized) => {
                if authorized.phone
                    && forwarded.split('?').next() == Some(crate::phone::CREATE_VIEWER_TICKET)
                {
                    // Whatever the machine does with the request, a phone's ticket is
                    // for looking: view only, five minutes, nothing of the computer.
                    if let Err(why) = crate::phone::clamp_ticket_request(&mut request).await {
                        return refuse(
                            request.headers(),
                            StatusCode::BAD_REQUEST,
                            GrpcCode::InvalidArgument,
                            why,
                        );
                    }
                }
                if let Some(client) = authorized.client {
                    grace = matches!(client.gate, crate::device_api::Gate::Grace);
                    identity = Some(client.who);
                }
                phone_call = authorized.phone;
                ticket_user = authorized.ticket_user;
                authorized_at = authorized.at;
            }
            Err(response) => return response,
        }
    } else if relay.config.require_client_credentials
        && !has_client_credential(
            relay.config.push.is_some(),
            request.method(),
            request.uri(),
            request.headers(),
            &forwarded,
        )
    {
        auth_log::rejected(
            request.headers(),
            Route::Proxy,
            Reason::SpacesdCredentialMissing,
            None,
        );
        return refuse(
            request.headers(),
            StatusCode::UNAUTHORIZED,
            GrpcCode::Unauthenticated,
            "the relay forwards only requests carrying a spacesd credential",
        );
    }
    // The caller's account token is for the relay. A machine that joined with a
    // static token is not the account's, and must not get it.
    request.headers_mut().remove(RELAY_AUTHORIZATION_HEADER);
    let machine = match machine {
        Some(machine) => Some(machine),
        None => relay.await_reconnect(&id).await,
    };
    // The capability is checked on the machine the call is about to be sent to, not
    // only on the one found when it was authorized: a computer that reconnects during
    // the grace after a relay start (an old one, without the header) is the one the
    // request was waiting for.
    if phone_call && machine.as_ref().is_some_and(|m| !m.phone_support) {
        return refuse(
            request.headers(),
            StatusCode::FORBIDDEN,
            GrpcCode::PermissionDenied,
            PHONE_OLD_COMPUTER,
        );
    }
    let Some(machine) = machine else {
        return refuse_offline(request.headers(), &id);
    };
    // Checked before the stream opens, so a client hears why instead of
    // losing a stream that starts and dies.
    if let Err(refusal) = relay.budget.check() {
        return refuse_over_budget(&relay, request.headers(), refusal);
    }
    if machine.active.fetch_add(1, Ordering::SeqCst) >= relay.config.max_streams_per_machine {
        machine.active.fetch_sub(1, Ordering::SeqCst);
        return refuse(
            request.headers(),
            StatusCode::SERVICE_UNAVAILABLE,
            GrpcCode::ResourceExhausted,
            TOO_MANY_STREAMS,
        );
    }
    // The global memory budget (S7): checked in addition to the per-machine
    // cap above, so one account's worth of machines (or one machine with
    // many slow-reading clients) cannot by itself buffer enough to bring
    // down every other machine's connection. Backpressure, not buffering:
    // refused outright, never queued.
    let upload =
        request.version() == Version::HTTP_2 && !http_body::Body::is_end_stream(request.body());
    let holder = match &machine.registrant {
        Registrant::Account(owner) => account_registrant(owner),
        // The operator's own: no account to tell them apart by.
        Registrant::Static(_) => format!("machine:{id}"),
    };
    let places = relay.streams.take(&holder, upload);
    let (in_budget, upload) = match places {
        Ok(places) => places,
        Err(full) => {
            machine.active.fetch_sub(1, Ordering::SeqCst);
            relay.streams_refused.fetch_add(1, Ordering::Relaxed);
            let mut response = refuse(
            request.headers(),
            StatusCode::SERVICE_UNAVAILABLE,
            GrpcCode::ResourceExhausted,
            match full {
                NoPlace::Relay => "the relay is at its concurrent-stream budget; retry shortly",
                NoPlace::Account => {
                    "this computer's account has its share of the relay's concurrent streams open; \
                     close some, or retry shortly"
                }
            },
        );
            // Like the join-limit refusals: a jittered 1 to 5 s, so clients that
            // all reopen their streams after a relay restart do not return
            // together (`transport.rs` honors it).
            let unit = {
                use rand::Rng as _;
                rand::thread_rng().gen::<f64>()
            };
            let secs = crate::join_limit::retry_after_secs(
                Duration::from_secs(1),
                Duration::from_secs(4),
                unit,
            );
            if let Ok(v) = HeaderValue::from_str(&secs.to_string()) {
                response.headers_mut().insert(header::RETRY_AFTER, v);
            }
            return response;
        }
    };
    if let Some(who) = &identity {
        machine.client_enter(who);
    }
    // Measure only: past the allowance the stream still goes through, with
    // a header the client turns into an upgrade prompt (CUA-1360).
    // A ticketed WebSocket (a viewer's media stream) carries no account:
    // it is metered as the account that last used the machine.
    let mut metering = None;
    let metered_as = match &identity {
        Some(who) => Some(who.clone()),
        None if account_machine
            && !public_share
            && request.headers().contains_key(header::UPGRADE) =>
        {
            machine.recent_client().filter(|who| {
                metering = relay.hold_recent_client(&machine, who);
                metering.is_some()
            })
        }
        None => None,
    };
    // An enforced plan (Pro) is refused at its live-session limit: a
    // WebSocket upgrade or a long gRPC stream that would open one session
    // too many gets 429 (ResourceExhausted for gRPC) here, whatever client
    // sent it. Decided at stream open from the method path; short unary
    // calls are never refused. In-memory, one lock, no network.
    let hold = request.headers().contains_key(header::UPGRADE)
        || holds_grpc_session(request.headers(), request.uri().path());
    let metered = match metered_as.as_ref() {
        Some(who) if hold => match relay.meter.enter_enforced(who, &id) {
            Ok(m) => m,
            Err(refusal) => {
                machine.active.fetch_sub(1, Ordering::SeqCst);
                if let Some(i) = &identity {
                    machine.client_leave(&i.user);
                }
                let mut response = refuse(
                    request.headers(),
                    StatusCode::TOO_MANY_REQUESTS,
                    GrpcCode::ResourceExhausted,
                    refusal.message(),
                );
                let h = response.headers_mut();
                for (k, v) in [
                    ("x-cua-relay-error", refusal.code.to_owned()),
                    ("x-cua-relay-plan", refusal.plan.clone()),
                    ("x-cua-relay-used", refusal.used.to_string()),
                    ("x-cua-relay-limit", refusal.limit.to_string()),
                ] {
                    if let Ok(v) = HeaderValue::from_str(&v) {
                        h.insert(k, v);
                    }
                }
                return response;
            }
        },
        Some(who) => relay.meter.enter(who, &id),
        None => None,
    };
    drop(metering);
    let allowance = metered.as_ref().and_then(|(_, over)| {
        crate::meter::allowance_header(*over, &relay.meter.config().upgrade_url)
    });
    let metered_user = metered_as.filter(|_| metered.is_some()).map(|w| w.user);
    let stream_user = identity
        .as_ref()
        .map(|w| w.user.clone())
        .or_else(|| ticket_user.clone());
    let ticket_user = ticket_user.filter(|t| Some(t) != stream_user.as_ref());
    let cut = StreamCut {
        account: machine.cut_token(stream_user.as_deref(), phone_call),
        ticket: ticket_user
            .as_deref()
            .map(|user| machine.cut_token(Some(user), phone_call)),
    };
    let guard = ActiveGuard(
        machine.clone(),
        identity.map(|w| w.user),
        in_budget,
        metered.map(|(stream, _)| stream),
    );
    // A revoke that landed between authorizing this request and taking
    // its cut token: its cut missed this stream, so refuse it here (the
    // guard undoes the counts).
    for user in stream_user.iter().chain(&ticket_user) {
        if relay.grants.revoked_since(&id, user, authorized_at) {
            return refuse(
                request.headers(),
                StatusCode::FORBIDDEN,
                GrpcCode::PermissionDenied,
                crate::grants::TICKET_REVOKED,
            );
        }
    }
    let stream = match machine.handle.open().await {
        Ok(s) => s,
        // The tunnel is full: as past `max_streams_per_machine`.
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
            return refuse(
                request.headers(),
                StatusCode::SERVICE_UNAVAILABLE,
                GrpcCode::ResourceExhausted,
                TOO_MANY_STREAMS,
            )
        }
        Err(e) => {
            return refuse(
                request.headers(),
                StatusCode::BAD_GATEWAY,
                GrpcCode::Unavailable,
                format!("computer tunnel: {e}"),
            )
        }
    };
    let stream = Counted::new(stream, machine.counters.clone(), relay.budget.clone());
    // The budget can still run out once the stream is open: the client hears
    // that, and not that the computer failed.
    let refused = stream.refused();
    let content_type: HeaderMap = request
        .headers()
        .get(header::CONTENT_TYPE)
        .map(|v| (header::CONTENT_TYPE, v.clone()))
        .into_iter()
        .collect();
    let failed = |step: &str, e: hyper::Error| match refused.get() {
        Some(refusal) => refuse_over_budget(&relay, &content_type, *refusal),
        None => text(StatusCode::BAD_GATEWAY, format!("{step}: {e}")),
    };
    let io = TokioIo::new(stream.compat());

    let is_upgrade =
        request.version() <= Version::HTTP_11 && request.headers().contains_key(header::UPGRADE);
    let client_upgrade = is_upgrade.then(|| hyper::upgrade::on(&mut request));
    let client_connection = request.extensions_mut().remove::<ClientConnection>();
    let client_connection = client_connection.map(|ClientConnection(token)| token);
    // What ends the request on the client's side.
    let client = CLIENT_STREAM.try_with(CancellationToken::clone).ok();
    let client = client.or_else(|| client_connection.clone());
    let done = CancellationToken::new();
    let carried = Carried {
        tasks: ComputerTasks::default(),
        done: done.clone(),
        client,
    };
    let done = done.drop_guard();
    if let Some(upload) = upload {
        request = request.map(|body| {
            Body::new(UploadBody {
                body,
                in_budget: Some(upload),
            })
        });
    }
    if !prefix.is_empty() {
        if let Ok(value) = HeaderValue::from_str(&prefix) {
            request.headers_mut().insert("x-forwarded-prefix", value);
        }
    }
    if request.version() == Version::HTTP_2 {
        let (mut sender, connection) =
            match hyper::client::conn::http2::Builder::new(carried.tasks.clone())
                .initial_stream_window_size(COMPUTER_HTTP2_WINDOW)
                .initial_connection_window_size(COMPUTER_HTTP2_WINDOW)
                .max_send_buf_size(COMPUTER_HTTP2_SEND_BYTES)
                .handshake(io)
                .await
            {
                Ok(pair) => pair,
                Err(e) => return failed("h2 handshake", e),
            };
        // hyper drives the h2 connection on its own task, so the response
        // body (not the connection future) carries the guard and the cut.
        let guard = Arc::new(guard);
        let body_guard = guard.clone();
        let body_cut = cut.clone();
        tokio::spawn(carried.run(connection, guard, cut));
        let authority = request
            .headers()
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
            .map(str::to_owned)
            .or_else(|| request.uri().authority().map(|a| a.to_string()))
            .unwrap_or_else(|| "spacesd".into());
        match format!("http://{authority}{forwarded}").parse() {
            Ok(uri) => *request.uri_mut() = uri,
            Err(_) => {
                return refuse(
                    request.headers(),
                    StatusCode::BAD_REQUEST,
                    GrpcCode::InvalidArgument,
                    "invalid path",
                )
            }
        }
        for name in HOP_BY_HOP {
            request.headers_mut().remove(*name);
        }
        request.headers_mut().remove(header::HOST);
        return match sender.send_request(request).await {
            Ok(mut response) => {
                if let Some(client) = &ticket_client {
                    if crate::viewer::refused_by_machine(response.status(), response.headers()) {
                        relay.viewer_limits().ticket_failed(client);
                    }
                }
                harden_response(
                    response.headers_mut(),
                    &forwarded,
                    share.as_ref(),
                    relay.config.push.is_some(),
                );
                if share.as_ref().is_some_and(|sh| sh.isolated) {
                    response.extensions_mut().insert(IsolatedShareResponse);
                }
                if grace {
                    crate::device_api::flag_grace(&relay, response.headers_mut());
                }
                if let Some(v) = allowance {
                    response
                        .headers_mut()
                        .insert(crate::meter::ALLOWANCE_HEADER, v);
                }
                response.map(|b| Body::new(GuardedBody::new(b, body_guard, body_cut, done)))
            }
            Err(e) => failed("forward", e),
        };
    }

    let (mut sender, connection) = match hyper::client::conn::http1::Builder::new()
        .max_buf_size(COMPUTER_HTTP1_BYTES)
        .handshake(io)
        .await
    {
        Ok(pair) => pair,
        Err(e) => return failed("h1 handshake", e),
    };
    let upgrade_cut = cut.clone();
    // The upgraded socket outlives the HTTP connection task; both hold the
    // guard so presence and stream limits cover WebSockets.
    let guard = Arc::new(guard);
    let upgrade_guard = guard.clone();
    let body_guard = guard.clone();
    let body_cut = cut.clone();
    tokio::spawn(carried.run(connection.with_upgrades(), guard, cut));
    match forwarded.parse() {
        Ok(uri) => *request.uri_mut() = uri,
        Err(_) => return text(StatusCode::BAD_REQUEST, "invalid path"),
    }
    if !is_upgrade {
        for name in HOP_BY_HOP {
            request.headers_mut().remove(*name);
        }
    }
    let mut response = match sender.send_request(request).await {
        Ok(r) => r,
        Err(e) => return failed("forward", e),
    };
    if let Some(client) = &ticket_client {
        if crate::viewer::refused_by_machine(response.status(), response.headers()) {
            relay.viewer_limits().ticket_failed(client);
        }
    }
    harden_response(
        response.headers_mut(),
        &forwarded,
        share.as_ref(),
        relay.config.push.is_some(),
    );
    if share.as_ref().is_some_and(|sh| sh.isolated) {
        response.extensions_mut().insert(IsolatedShareResponse);
    }
    if grace {
        crate::device_api::flag_grace(&relay, response.headers_mut());
    }
    if let Some(v) = allowance {
        response
            .headers_mut()
            .insert(crate::meter::ALLOWANCE_HEADER, v);
    }
    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        if let Some(user) = &metered_user {
            relay.meter.mark_live(user, &id);
            // The upgrade that opens one session too many gets the prompt.
            if let Some(v) = crate::meter::allowance_header(
                relay.meter.over_now(user),
                &relay.meter.config().upgrade_url,
            ) {
                response
                    .headers_mut()
                    .insert(crate::meter::ALLOWANCE_HEADER, v);
            }
        }
        if let Some(client_upgrade) = client_upgrade {
            let machine_upgrade = hyper::upgrade::on(&mut response);
            tokio::spawn(async move {
                let _guard = upgrade_guard;
                // The client's side is there once it has taken the answer,
                // which may be never.
                let relayed = async {
                    let (client, machine) = tokio::try_join!(client_upgrade, machine_upgrade)?;
                    let (mut client, mut machine) = (TokioIo::new(client), TokioIo::new(machine));
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut machine).await;
                    Ok::<_, hyper::Error>(())
                };
                // Blocked on a computer that does not read, the copy would not
                // notice that the client is gone.
                let gone = async {
                    match &client_connection {
                        Some(gone) => gone.cancelled().await,
                        None => std::future::pending().await,
                    }
                    tokio::time::sleep(LAST_WORDS).await;
                };
                tokio::select! {
                    ended = relayed => if let Err(e) = ended {
                        tracing::debug!(%e, "upgrade failed");
                    },
                    () = upgrade_cut.cancelled() => {}
                    () = gone => {}
                }
            });
        }
    }
    response.map(|b| Body::new(GuardedBody::new(b, body_guard, body_cut, done)))
}

/// Path prefix of the HTML5 viewer spacesd serves at a fixed location
/// (`cua_spacesd_html5::VIEWER_PATH`; not depended on directly, since
/// `cua-spacesd` is server-only and the viewer is client code). It is the
/// only machine-served page allowed to render as HTML on the relay's own
/// origin (S6): everything else a machine sends back is data a client
/// library parses (gRPC, gRPC-Web, `/files`), never a page a browser should
/// navigate to.
const KNOWN_VIEWER_PATH: &str = "/viewer";

/// Response headers a browser applies to more than the response: to the whole
/// origin, its subdomains or (cookies cleared by `Clear-Site-Data`) the
/// registrable domain. Other computers and the relay's sign-in live there, so
/// they are not a machine's to send: `NEL` would report the addresses of other
/// computers' requests to it, `Clear-Site-Data` would sign everyone out.
const ORIGIN_WIDE_HEADERS: &[&str] = &[
    "alt-svc",
    "clear-site-data",
    "nel",
    "report-to",
    "strict-transport-security",
];

/// The policy of every machine response outside the viewer, whatever the
/// machine sent: no script, no subresource, no frame, and an opaque origin.
const MACHINE_CSP: &str = "default-src 'none'; frame-ancestors 'none'; sandbox";

/// Whether a browser could run script from a response with these headers by
/// opening it: HTML, any XML (XHTML and SVG included, and XML may name an
/// XSLT stylesheet), or a multipart stream whose parts may be either.
///
/// Every `Content-Type` value counts, comma-joined ones too, since browsers
/// differ in which one they take. One that is not readable text counts as
/// active.
fn is_active_document(headers: &HeaderMap) -> bool {
    headers.get_all(header::CONTENT_TYPE).iter().any(|value| {
        let Ok(value) = value.to_str() else {
            return true;
        };
        value.split(',').any(|one| {
            // Browsers end the type at a space or `(` as well as at `;`.
            let essence = one
                .trim()
                .split([';', ' ', '\t', '('])
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            matches!(
                essence.as_str(),
                "text/html" | "text/xsl" | "multipart/x-mixed-replace"
            ) || essence.ends_with("/xml")
                || essence.ends_with("+xml")
        })
    })
}

/// Whether the machine already sent exactly one `Content-Disposition`, an
/// `attachment` (which may name the file).
fn is_attachment(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all(header::CONTENT_DISPOSITION).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return false;
    };
    value
        .to_str()
        .ok()
        .and_then(|v| v.split(';').next())
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("attachment"))
}

/// Hardens a machine's response before it reaches the client (S6). Every
/// account machine shares the relay's own origin (path mode) and, in host
/// mode, its parent registrable domain (until machines move to a separate
/// origin entirely; see the crate README). A machine an attacker registers
/// (S5 lowers the odds, but does not make it impossible) must not be able
/// to use that shared origin against other users: to set a cookie there, to
/// claim a broader Service Worker scope than its own page and intercept
/// later requests (including another machine's viewer page), or to get a
/// browser to render its response as a page at all outside the one known
/// viewer path.
/// Hardens a response for the kind of origin it is served on. A share's
/// own origin may render the shared app's HTML (nothing else lives there);
/// everywhere else the rules of [`harden_machine_response`] stand, with the
/// share headers added for `/share/` paths.
fn harden_response(
    headers: &mut HeaderMap,
    forwarded_path: &str,
    share: Option<&ShareCtx>,
    phone: bool,
) {
    // The computer answered. It cannot claim to be the relay: whatever it
    // sent under the probe-contract header is replaced.
    headers.insert(
        crate::route_marker::HEADER,
        HeaderValue::from_static(crate::route_marker::RouteMarker::Forwarded.as_str()),
    );
    for name in ORIGIN_WIDE_HEADERS {
        headers.remove(*name);
    }
    match share {
        Some(sh) if sh.isolated => {
            headers.remove("service-worker-allowed");
            headers.remove("service-worker");
            // Cookies stay host-only on this one share's origin.
            crate::share_web::sanitize_set_cookies(headers);
            headers.insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            // Share links are not for search engines or referrer leaks.
            headers.insert(
                header::REFERRER_POLICY,
                HeaderValue::from_static("no-referrer"),
            );
            headers.insert(
                "x-robots-tag",
                HeaderValue::from_static("noindex, nofollow"),
            );
            if !headers.contains_key(header::CONTENT_SECURITY_POLICY) {
                headers.insert(
                    header::CONTENT_SECURITY_POLICY,
                    HeaderValue::from_static("frame-ancestors 'self'"),
                );
            }
        }
        Some(_) => {
            harden_machine_response(headers, forwarded_path, phone);
            headers.insert(
                header::REFERRER_POLICY,
                HeaderValue::from_static("no-referrer"),
            );
            headers.insert(
                "x-robots-tag",
                HeaderValue::from_static("noindex, nofollow"),
            );
        }
        None => harden_machine_response(headers, forwarded_path, phone),
    }
}

fn harden_machine_response(headers: &mut HeaderMap, forwarded_path: &str, phone: bool) {
    // spacesd sets no cookies (bearer tokens and tickets only); refuse one
    // that would ride the relay's own domain.
    headers.remove(header::SET_COOKIE);
    // `Service-Worker-Allowed` widens a worker's scope past its own script's
    // directory; without it a worker can only control paths at or below
    // where it was fetched from, but every machine's own script still sits
    // under the *same* origin as every other machine (path mode) or the
    // same parent domain (host mode), so strip it outright rather than try
    // to validate a scope.
    headers.remove("service-worker-allowed");
    headers.remove("service-worker");
    let path = forwarded_path.split('?').next().unwrap_or(forwarded_path);
    let is_known_viewer = path == KNOWN_VIEWER_PATH || path.starts_with("/viewer/");
    if is_known_viewer {
        // With phone support on, a viewer page a machine serves (to a caller
        // with a credential) runs in an opaque origin too: it cannot touch
        // this origin whatever it contains.
        if !phone {
            return;
        }
        let csp = headers
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("default-src 'self'")
            .to_owned();
        // Whatever the machine wrote about `sandbox` is dropped (a word in a
        // report-uri or a lax `sandbox allow-same-origin` must not count): the
        // relay's own directive is the only one. A comma starts another policy
        // in the same header, so each is read on its own; otherwise a
        // `sandbox` after a comma would be missed, and would win as the first
        // of its policy.
        let policies: Vec<String> = csp
            .split(',')
            .map(|policy| {
                let mut directives: Vec<&str> = policy
                    .split(';')
                    .map(str::trim)
                    .filter(|d| !d.is_empty())
                    .filter(|d| {
                        !d.split_ascii_whitespace()
                            .next()
                            .is_some_and(|name| name.eq_ignore_ascii_case("sandbox"))
                    })
                    .collect();
                directives.push("sandbox allow-scripts");
                directives.join("; ")
            })
            .collect();
        if let Ok(v) = HeaderValue::from_str(&policies.join(", ")) {
            headers.insert(header::CONTENT_SECURITY_POLICY, v);
        }
    } else {
        if is_active_document(headers) {
            // Never let a browser render an arbitrary machine response as a
            // page outside the one path meant to serve one.
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            );
            if !is_attachment(headers) {
                headers.insert(
                    header::CONTENT_DISPOSITION,
                    HeaderValue::from_static("attachment"),
                );
            }
        }
        // Replaces every policy the machine sent: it has no say in this one.
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(MACHINE_CSP),
        );
    }
    // Belt and suspenders against MIME-sniffing a crafted response into
    // something a browser executes or renders. The known viewer already
    // sets this itself (cua_spacesd_html5::serve); inserting again is a
    // harmless no-op for it.
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
}

/// One request on its way to a computer.
struct Carried {
    tasks: ComputerTasks,
    /// The response was sent, given up, or never came.
    done: CancellationToken,
    /// Ends the request on the client's side, where there is a way to.
    client: Option<CancellationToken>,
}

impl Carried {
    /// Drives `connection` to the computer until the response is done or cut.
    /// However that ends, nothing of the connection is left: blocked on a
    /// computer that does not read, it would not notice that its client is
    /// gone.
    async fn run(
        self,
        connection: impl std::future::Future,
        guard: Arc<ActiveGuard>,
        cut: StreamCut,
    ) {
        let Self {
            tasks,
            done,
            client,
        } = self;
        let end_tasks = tasks.end.clone().drop_guard();
        let closed = async {
            connection.await;
            tasks.running.close();
            tasks.running.wait().await;
        };
        {
            tokio::pin!(closed);
            tokio::select! {
                () = &mut closed => {}
                () = cut.clone().cancelled() => {}
                () = done.cancelled() => {
                    // Says goodbye to the computer, or hands an upgraded
                    // connection over.
                    let _ = tokio::time::timeout(CLOSE_WITHIN, closed).await;
                    return;
                }
            }
        }
        drop((end_tasks, guard));
        // The response has its own guard, and ends with an error once it is
        // cut. Unless its client takes nothing: then it is not asked for more,
        // and would keep its place for as long as the client likes.
        tokio::select! {
            () = done.cancelled() => return,
            () = cut.cancelled() => {}
        }
        let taken = tokio::time::timeout(CLOSE_WITHIN, done.cancelled()).await;
        if let (Err(_), Some(client)) = (taken, client) {
            client.cancel();
        }
    }
}

/// Runs hyper's tasks of one connection to a computer, so that they can be
/// ended with it.
#[derive(Clone, Default)]
struct ComputerTasks {
    running: tokio_util::task::TaskTracker,
    end: CancellationToken,
}

impl<F> hyper::rt::Executor<F> for ComputerTasks
where
    F: std::future::Future + Send + 'static,
    F::Output: Send,
{
    fn execute(&self, task: F) {
        let end = self.end.clone();
        self.running.spawn(async move {
            tokio::select! {
                _ = task => {}
                () = end.cancelled() => {}
            }
        });
    }
}

/// An HTTP/2 request body. It counts as an upload in the stream budget until
/// the connection to the computer has taken the last of it.
struct UploadBody {
    body: Body,
    in_budget: Option<InBudget>,
}

impl http_body::Body for UploadBody {
    type Data = bytes::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let frame = std::pin::Pin::new(&mut self.body).poll_frame(cx);
        let ended = match &frame {
            std::task::Poll::Ready(Some(Ok(_))) => self.body.is_end_stream(),
            std::task::Poll::Ready(_) => true,
            std::task::Poll::Pending => false,
        };
        if ended {
            self.in_budget = None;
        }
        frame
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.body.size_hint()
    }
}

/// A forwarded response body that keeps the stream's [`ActiveGuard`] alive
/// until it ends and fails as soon as the machine's clients are cut.
struct GuardedBody {
    inner: hyper::body::Incoming,
    _guard: Arc<ActiveGuard>,
    cut: futures_util::future::BoxFuture<'static, ()>,
    _done: tokio_util::sync::DropGuard,
}

impl GuardedBody {
    fn new(
        inner: hyper::body::Incoming,
        guard: Arc<ActiveGuard>,
        cut: StreamCut,
        done: tokio_util::sync::DropGuard,
    ) -> Self {
        Self {
            inner,
            _guard: guard,
            // Stays ready: a body may be polled again after its error.
            cut: Box::pin(futures_util::future::maybe_done(cut.cancelled())),
            _done: done,
        }
    }
}

impl http_body::Body for GuardedBody {
    type Data = bytes::Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        if std::future::Future::poll(self.cut.as_mut(), cx).is_ready() {
            return std::task::Poll::Ready(Some(Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "the host stopped sharing",
            ))));
        }
        std::pin::Pin::new(&mut self.inner)
            .poll_frame(cx)
            .map_err(std::io::Error::other)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relay(domain: Option<&str>) -> Relay {
        Relay::new(RelayConfig {
            host_domain: domain.map(str::to_owned),
            ..RelayConfig::default()
        })
    }

    /// A stalled state volume (an I/O pause) must not hold `/readyz` or
    /// `/metrics`, and `/healthz` stays disk-free: a short pause keeps the
    /// last result (ready) and a long wedge reports not ready, with the
    /// stuck time in the body and the metric.
    #[tokio::test]
    async fn a_stalled_volume_does_not_block_readyz_and_a_long_wedge_is_reported() {
        use tower::ServiceExt as _;
        let dir = tempfile::tempdir().unwrap();
        let relay = Relay::new(RelayConfig {
            state_file: Some(dir.path().join("relay.json")),
            ..RelayConfig::default()
        });
        let router = relay.router();
        let get = |path: &'static str| {
            let router = router.clone();
            async move {
                let started = Instant::now();
                let r = router
                    .oneshot(
                        axum::http::Request::get(path)
                            .body(axum::body::Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let status = r.status();
                let bytes = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
                (
                    status,
                    String::from_utf8_lossy(&bytes).into_owned(),
                    started.elapsed(),
                )
            }
        };
        let (s, _, _) = get("/readyz").await;
        assert_eq!(s, StatusCode::OK);

        relay.storage.stall_probe_for_test(Duration::from_secs(8));
        tokio::time::sleep(Duration::from_millis(1100)).await; // cached probe expires
        let (s, body, took) = get("/readyz").await;
        assert_eq!(
            s,
            StatusCode::OK,
            "a short pause keeps the last result: {body}"
        );
        assert!(took < Duration::from_secs(2), "readyz took {took:?}");
        let (s, _, took) = get("/healthz").await;
        assert_eq!(s, StatusCode::NO_CONTENT);
        assert!(took < Duration::from_millis(500), "healthz took {took:?}");

        tokio::time::sleep(crate::storage::PROBE_STUCK).await;
        let (s, body, took) = get("/readyz").await;
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert!(body.contains("not answering"), "{body}");
        assert!(took < Duration::from_secs(2), "readyz took {took:?}");
        let (_, metrics, took) = get("/metrics").await;
        assert!(took < Duration::from_secs(2), "metrics took {took:?}");
        assert!(
            metrics.contains("cua_relay_state_probe_running_seconds 5")
                || metrics.contains("cua_relay_state_probe_running_seconds 6"),
            "{metrics}"
        );
        let (s, _, _) = get("/healthz").await;
        assert_eq!(s, StatusCode::NO_CONTENT);
    }

    #[test]
    fn path_routing_without_a_host_domain() {
        let r = relay(None);
        let h = HeaderMap::new();
        assert_eq!(
            route(
                &r,
                &"/m/abc123/cua.env.v1.SystemService/Health?x=1"
                    .parse()
                    .unwrap(),
                &h
            ),
            Some((
                "abc123".into(),
                "/cua.env.v1.SystemService/Health?x=1".into(),
                "/m/abc123".into()
            ))
        );
        assert_eq!(route(&r, &"/m/abc123".parse().unwrap(), &h).unwrap().1, "/");
    }

    #[test]
    fn a_host_domain_routes_by_subdomain_and_refuses_path_mode() {
        // S6: once a machine has its own origin, the shared `/m/<id>` path
        // on the main origin no longer forwards anything, so a machine
        // response can no longer be used against that shared origin.
        let r = relay(Some("relay.example"));
        let h = HeaderMap::new();
        assert_eq!(
            route(
                &r,
                &"/m/abc123/cua.env.v1.SystemService/Health?x=1"
                    .parse()
                    .unwrap(),
                &h
            ),
            None
        );
        let mut host = HeaderMap::new();
        host.insert(header::HOST, "abc123.relay.example:443".parse().unwrap());
        assert_eq!(
            route(&r, &"/files?sig=x".parse().unwrap(), &host),
            Some(("abc123".into(), "/files?sig=x".into(), String::new()))
        );
        // Host names have no case.
        let mut upper = HeaderMap::new();
        upper.insert(header::HOST, "ABC123.Relay.Example".parse().unwrap());
        assert_eq!(
            route(&r, &"/files?sig=x".parse().unwrap(), &upper),
            route(&r, &"/files?sig=x".parse().unwrap(), &host)
        );
        assert_eq!(route(&relay(None), &"/files".parse().unwrap(), &host), None);
    }

    fn kept(domain: &str) -> Relay {
        Relay::new(RelayConfig {
            host_domain: Some(domain.into()),
            keep_path_mode: true,
            public_url: Some("https://relay.example".into()),
            ..RelayConfig::default()
        })
    }

    #[test]
    fn keep_path_mode_forwards_both_modes() {
        let r = kept("m.share.example");
        let h = HeaderMap::new();
        assert_eq!(
            route(
                &r,
                &"/m/abc123/cua.env.v1.SystemService/Health".parse().unwrap(),
                &h
            ),
            Some((
                "abc123".into(),
                "/cua.env.v1.SystemService/Health".into(),
                "/m/abc123".into()
            ))
        );
        let mut host = HeaderMap::new();
        host.insert(header::HOST, "abc123.m.share.example".parse().unwrap());
        assert_eq!(
            route(&r, &"/files".parse().unwrap(), &host),
            Some(("abc123".into(), "/files".into(), String::new()))
        );
        assert_eq!(
            r.machine_url(&h, "abc123"),
            "https://abc123.m.share.example"
        );
    }

    #[test]
    fn browsers_on_old_share_links_go_to_the_share_origin() {
        const ID: &str = "0123456789abcdef0123456789abcdef";
        let r = kept("m.share.example");
        let h = HeaderMap::new();
        let token = "a".repeat(40);
        let go = |r: &Relay, path: &str, h: &HeaderMap| {
            legacy_share_redirect(r, &path.parse().unwrap(), h)
        };
        assert_eq!(
            go(&r, &format!("/m/{ID}/share/pub/{token}/app/x.js?v=1"), &h).as_deref(),
            Some(
                format!("https://p{token}-0123456789abcdef.m.share.example/app/x.js?v=1").as_str()
            )
        );
        assert_eq!(
            go(&r, &format!("/m/{ID}/share/pub/{token}"), &h).as_deref(),
            Some(format!("https://p{token}-0123456789abcdef.m.share.example/").as_str())
        );
        assert_eq!(
            go(&r, &format!("/m/{ID}/share/aaaa1111bbbb2222/"), &h).as_deref(),
            Some("https://saaaa1111bbbb2222-0123456789abcdef.m.share.example/")
        );
        // A tool with an account token keeps path mode.
        for name in ["authorization", RELAY_AUTHORIZATION_HEADER] {
            let mut bearer = HeaderMap::new();
            bearer.insert(name, "Bearer t".parse().unwrap());
            assert_eq!(
                go(&r, &format!("/m/{ID}/share/aaaa1111bbbb2222/"), &bearer),
                None,
                "{name}"
            );
        }
        // Not a share, a malformed share id, a non-hex machine id: routed as before.
        assert_eq!(go(&r, &format!("/m/{ID}/files"), &h), None);
        assert_eq!(go(&r, &format!("/m/{ID}/share/nothex/"), &h), None);
        assert_eq!(
            go(&r, "/m/my-machine-name/share/aaaa1111bbbb2222/", &h),
            None
        );
        // Without keep_path_mode (or without a host domain) nothing redirects.
        let strict = relay(Some("m.share.example"));
        assert_eq!(
            go(&strict, &format!("/m/{ID}/share/aaaa1111bbbb2222/"), &h),
            None
        );
        assert_eq!(
            go(
                &relay(None),
                &format!("/m/{ID}/share/aaaa1111bbbb2222/"),
                &h
            ),
            None
        );
    }

    #[tokio::test]
    async fn registered_non_hex_machine_redirects_to_its_issued_share_label() {
        const ID: &str = "space-0123456789abcdef";
        let r = kept("m.share.example");
        let h = HeaderMap::new();
        let token = "a".repeat(40);
        let go = |path: &str| legacy_share_redirect(&r, &path.parse().unwrap(), &h);
        assert_eq!(crate::share_web::derived_label(ID), None);
        assert_eq!(go(&format!("/m/{ID}/share/aaaa1111bbbb2222/")), None);
        let (record, _) = r
            .register_machine(&person("ada"), ID, None, None, true)
            .await
            .unwrap();
        let label = &record.share_label;
        assert!(crate::share_web::is_machine_label(label));
        assert_eq!(
            go(&format!("/m/{ID}/share/aaaa1111bbbb2222/app?v=1")).as_deref(),
            Some(format!("https://saaaa1111bbbb2222-{label}.m.share.example/app?v=1").as_str())
        );
        assert_eq!(
            go(&format!("/m/{ID}/share/pub/{token}")).as_deref(),
            Some(format!("https://p{token}-{label}.m.share.example/").as_str())
        );
    }

    #[test]
    fn machine_url_prefers_the_host_domain() {
        let mut config = RelayConfig {
            public_url: Some("https://relay.example".into()),
            ..RelayConfig::default()
        };
        let no_domain = Relay::new(config.clone());
        let h = HeaderMap::new();
        assert_eq!(
            no_domain.machine_url(&h, "abc123"),
            "https://relay.example/m/abc123"
        );
        config.host_domain = Some("m.relay.example".into());
        let with_domain = Relay::new(config);
        assert_eq!(
            with_domain.machine_url(&h, "abc123"),
            "https://abc123.m.relay.example"
        );
    }

    #[test]
    fn anonymous_requests_are_refused_but_credentials_pass() {
        let h = HeaderMap::new();
        assert!(!has_client_credential(
            true,
            &http::Method::GET,
            &"/m/a/x".parse().unwrap(),
            &h,
            "/x"
        ));
        // The liveness probe is a credential-less pass as it always was, and
        // not with phone support on (it would tell which ids are online).
        assert!(has_client_credential(
            false,
            &http::Method::GET,
            &"/m/a/health".parse().unwrap(),
            &h,
            "/health"
        ));
        assert!(!has_client_credential(
            true,
            &http::Method::GET,
            &"/m/a/health".parse().unwrap(),
            &h,
            "/health"
        ));
        assert!(has_client_credential(
            true,
            &http::Method::GET,
            &"/m/a/tunnel?ticket=v1.x".parse().unwrap(),
            &h,
            "/tunnel"
        ));
        assert!(has_client_credential(
            true,
            &http::Method::GET,
            &"/m/a/files?path=a&sig=b".parse().unwrap(),
            &h,
            "/files"
        ));
        let mut auth = HeaderMap::new();
        auth.insert("x-cua-env-authorization", "Bearer t".parse().unwrap());
        assert!(has_client_credential(
            true,
            &http::Method::GET,
            &"/m/a/x".parse().unwrap(),
            &auth,
            "/x"
        ));
        // Headers are stripped for account machines, so they are not a
        // credential that lets an anonymous request through there.
        assert!(!has_forwardable_credential(
            true,
            &http::Method::GET,
            &"/m/a/x".parse().unwrap(),
            &auth,
            "/x"
        ));
        assert!(has_forwardable_credential(
            true,
            &http::Method::GET,
            &"/m/a/tunnel?ticket=v1.x".parse().unwrap(),
            &auth,
            "/tunnel"
        ));
    }

    #[test]
    fn websocket_subprotocol_ticket_requires_upgrade_get_and_exact_token() {
        let mut ws = HeaderMap::new();
        ws.insert(header::UPGRADE, "websocket".parse().unwrap());
        ws.insert(header::CONNECTION, "Upgrade".parse().unwrap());
        ws.insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            "cua.live.v1, cua.ticket.v1.payload.sig".parse().unwrap(),
        );
        assert!(has_forwardable_credential(
            true,
            &http::Method::GET,
            &"/m/a/live/ws".parse().unwrap(),
            &ws,
            "/live/ws"
        ));
        assert!(has_forwardable_credential(
            true,
            &http::Method::GET,
            &"/m/a/media".parse().unwrap(),
            &ws,
            "/media"
        ));
        // Separate Sec-WebSocket-Protocol header lines and multi-token Connection work too.
        let mut split = HeaderMap::new();
        split.insert(header::UPGRADE, " WebSocket ".parse().unwrap());
        split.insert(header::CONNECTION, "keep-alive, Upgrade".parse().unwrap());
        split.append(
            header::SEC_WEBSOCKET_PROTOCOL,
            "cua.live.v1".parse().unwrap(),
        );
        split.append(
            header::SEC_WEBSOCKET_PROTOCOL,
            "cua.ticket.v1.payload.sig".parse().unwrap(),
        );
        assert!(has_forwardable_credential(
            true,
            &http::Method::GET,
            &"/m/a/live/ws".parse().unwrap(),
            &split,
            "/live/ws"
        ));
        // Legacy rcdp.v2.ticket. prefix still works on upgrades (including split Connection).
        let mut legacy = HeaderMap::new();
        legacy.insert(header::UPGRADE, "websocket".parse().unwrap());
        legacy.append(header::CONNECTION, "keep-alive".parse().unwrap());
        legacy.append(header::CONNECTION, "upgrade".parse().unwrap());
        legacy.insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            "rcdp.v2, rcdp.v2.ticket.v1.payload.sig".parse().unwrap(),
        );
        assert!(has_forwardable_credential(
            true,
            &http::Method::GET,
            &"/m/a/media".parse().unwrap(),
            &legacy,
            "/media"
        ));
        // Non-GET is rejected.
        assert!(!has_forwardable_credential(
            true,
            &http::Method::POST,
            &"/m/a/live/ws".parse().unwrap(),
            &ws,
            "/live/ws"
        ));
        // Missing Upgrade: websocket is rejected.
        let mut no_upgrade = HeaderMap::new();
        no_upgrade.insert(header::CONNECTION, "Upgrade".parse().unwrap());
        no_upgrade.insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            "cua.live.v1, cua.ticket.v1.payload.sig".parse().unwrap(),
        );
        assert!(!has_forwardable_credential(
            true,
            &http::Method::GET,
            &"/m/a/live/ws".parse().unwrap(),
            &no_upgrade,
            "/live/ws"
        ));
        // Missing Connection: upgrade (or Connection without the exact `upgrade` token) is rejected.
        for conn in [None, Some("keep-alive"), Some("close"), Some("upgraded")] {
            let mut h = HeaderMap::new();
            h.insert(header::UPGRADE, "websocket".parse().unwrap());
            if let Some(c) = conn {
                h.insert(header::CONNECTION, c.parse().unwrap());
            }
            h.insert(
                header::SEC_WEBSOCKET_PROTOCOL,
                "cua.live.v1, cua.ticket.v1.payload.sig".parse().unwrap(),
            );
            assert!(
                !has_forwardable_credential(
                    true,
                    &http::Method::GET,
                    &"/m/a/live/ws".parse().unwrap(),
                    &h,
                    "/live/ws"
                ),
                "connection={conn:?}"
            );
        }
        // Duplicate or multi-protocol Upgrade headers are rejected.
        for upgrades in [
            vec!["websocket", "h2c"],
            vec!["websocket", "websocket"],
            vec!["websocket, h2c"],
            vec!["h2c"],
        ] {
            let mut h = HeaderMap::new();
            for u in &upgrades {
                h.append(header::UPGRADE, u.parse().unwrap());
            }
            h.insert(header::CONNECTION, "Upgrade".parse().unwrap());
            h.insert(
                header::SEC_WEBSOCKET_PROTOCOL,
                "cua.live.v1, cua.ticket.v1.payload.sig".parse().unwrap(),
            );
            assert!(
                !has_forwardable_credential(
                    true,
                    &http::Method::GET,
                    &"/m/a/live/ws".parse().unwrap(),
                    &h,
                    "/live/ws"
                ),
                "upgrades={upgrades:?}"
            );
        }
        // Empty ticket, missing ticket, substring-only, or embedded whitespace/tab are rejected.
        for bad in [
            "cua.live.v1",
            "cua.live.v1, cua.ticket.",
            "cua.live.v1, rcdp.v2.ticket.",
            "cua.live.v1, fake-cua.ticket.v1.payload.sig",
            "cua.live.v1, cua.ticket.v1.payload sig",
            "cua.live.v1, cua.ticket.v1.payload\tsig",
            "cua.live.v1, cua.ticket. v1.payload.sig",
        ] {
            let mut h = HeaderMap::new();
            h.insert(header::UPGRADE, "websocket".parse().unwrap());
            h.insert(header::CONNECTION, "Upgrade".parse().unwrap());
            h.insert(header::SEC_WEBSOCKET_PROTOCOL, bad.parse().unwrap());
            assert!(
                !has_forwardable_credential(
                    true,
                    &http::Method::GET,
                    &"/m/a/live/ws".parse().unwrap(),
                    &h,
                    "/live/ws"
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn cors_route_excludes_api_paths_on_host_mode_subdomains() {
        let r = relay(Some("m.example.test"));
        let mut sub = HeaderMap::new();
        sub.insert(header::HOST, "abc12345.m.example.test".parse().unwrap());
        for path in [
            "/v1/info",
            "/v1/machines",
            "/v1/machines/abc12345",
            "/v1/devices",
            "/v1/devices/session",
            "/v1/push",
            "/v1/push/preferences",
        ] {
            assert_eq!(cors_route(&r, &path.parse().unwrap(), &sub), None, "{path}");
        }
        assert_eq!(
            cors_route(
                &r,
                &"/cua.live.v1.LiveCompanion/Status".parse().unwrap(),
                &sub
            ),
            Some(CorsRoute::LiveCompanion)
        );
        // Authority-only (HTTP/2-style) machine subdomain is also guarded.
        assert_eq!(
            cors_route(
                &r,
                &"https://abc12345.m.example.test/v1/machines"
                    .parse()
                    .unwrap(),
                &HeaderMap::new()
            ),
            None
        );
        // Apex domain and main relay origin still match the API routes.
        for host in ["m.example.test", "relay.example.test"] {
            let mut h = HeaderMap::new();
            h.insert(header::HOST, host.parse().unwrap());
            assert_eq!(
                cors_route(&r, &"/v1/info".parse().unwrap(), &h),
                Some(CorsRoute::Info),
                "{host}"
            );
            assert_eq!(
                cors_route(&r, &"/v1/machines/abc".parse().unwrap(), &h),
                Some(CorsRoute::Machines),
                "{host}"
            );
        }
    }

    #[tokio::test]
    async fn cut_user_terminates_phone_streams_and_allows_fresh_reconnect() {
        use tokio_util::compat::TokioAsyncReadCompatExt as _;
        let (a, _b) = tokio::io::duplex(64);
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let (handle, driver) = mux::spawn(
            a.compat(),
            yamux::Mode::Client,
            tx,
            mux::MAX_STREAMS,
            mux::DEFAULT_WINDOW_BYTES,
        );
        let machine = Machine {
            id: "m1".into(),
            registrant: Registrant::Static(0),
            token_sha256: None,
            version: "0.0.0".into(),
            phone_support: true,
            connected_at: SystemTime::now(),
            generation: 1,
            handle,
            counters: Arc::default(),
            active: AtomicU32::new(0),
            last_heartbeat: Mutex::new(Instant::now()),
            abort: driver.abort_handle(),
            clients_cut: Mutex::default(),
            user_cuts: Mutex::default(),
            clients: Mutex::default(),
        };

        let bob_phone = machine.cut_token(Some("bob"), true);
        let bob_pc = machine.cut_token(Some("bob"), false);
        let ada_phone = machine.cut_token(Some("ada"), true);

        // Cutting phones only leaves bob's computer and ada's phone intact.
        machine.cut_phones_of("bob");
        assert!(bob_phone.is_cancelled());
        assert!(!bob_pc.is_cancelled());
        assert!(!ada_phone.is_cancelled());

        // Cutting bob cancels both bob's phone and computer tokens, leaving ada untouched.
        let bob_phone_2 = machine.cut_token(Some("bob"), true);
        assert!(!bob_phone_2.is_cancelled());
        machine.cut_user("bob");
        assert!(bob_phone_2.is_cancelled());
        assert!(bob_pc.is_cancelled());
        assert!(!ada_phone.is_cancelled());

        // A subsequent phone stream for bob (e.g. after re-share) gets a fresh uncancelled token.
        let bob_phone_3 = machine.cut_token(Some("bob"), true);
        assert!(!bob_phone_3.is_cancelled());

        driver.abort();
    }

    fn idle_machine(id: &str, registrant: Registrant) -> Arc<Machine> {
        machine_over(tokio::io::duplex(64).0, id, registrant)
    }

    /// Connects a computer of `owner`, and returns the streams that reach it.
    fn connect(
        relay: &Relay,
        id: &str,
        owner: &str,
    ) -> tokio::sync::mpsc::Receiver<mux::MuxStream> {
        use tokio_util::compat::TokioAsyncReadCompatExt as _;
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        let (tx, reached) = tokio::sync::mpsc::channel(16);
        mux::spawn(
            theirs.compat(),
            yamux::Mode::Server,
            tx,
            mux::MAX_STREAMS,
            mux::DEFAULT_WINDOW_BYTES,
        );
        let machine = machine_over(ours, id, Registrant::Account(owner.into()));
        relay.machines.lock().unwrap().insert(id.into(), machine);
        reached
    }

    fn machine_over(a: tokio::io::DuplexStream, id: &str, registrant: Registrant) -> Arc<Machine> {
        use tokio_util::compat::TokioAsyncReadCompatExt as _;
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let (handle, driver) = mux::spawn(
            a.compat(),
            yamux::Mode::Client,
            tx,
            mux::MAX_STREAMS,
            mux::DEFAULT_WINDOW_BYTES,
        );
        Arc::new(Machine {
            id: id.into(),
            registrant,
            token_sha256: None,
            version: "0.0.0".into(),
            phone_support: false,
            connected_at: SystemTime::now(),
            generation: 1,
            handle,
            counters: Arc::default(),
            active: AtomicU32::new(0),
            last_heartbeat: Mutex::new(Instant::now()),
            abort: driver.abort_handle(),
            clients_cut: Mutex::default(),
            user_cuts: Mutex::default(),
            clients: Mutex::default(),
        })
    }

    fn person(user: &str) -> Identity {
        Identity {
            user: user.into(),
            account: user.into(),
            email: None,
            name: None,
            auth_time: None,
            issued_at: None,
            mfa: false,
            azp: None,
            orgs: Vec::new(),
        }
    }

    #[tokio::test]
    async fn a_stream_without_an_account_is_not_metered_as_an_erased_one() {
        let relay = relay(None);
        let machine = idle_machine("machine-0001", Registrant::Account("ada".into()));
        machine.client_enter(&person("bob"));

        let who = machine.recent_client().unwrap();
        assert_eq!(who.user, "bob");
        let hold = relay.hold_recent_client(&machine, &who).unwrap();
        // The erasure waits until the stream is in the meter.
        let erasing = relay.begin_erase("bob");
        {
            let done = erasing.requests_done();
            tokio::pin!(done);
            assert!(futures_util::poll!(done.as_mut()).is_pending());
            drop(hold);
            assert!(futures_util::poll!(done.as_mut()).is_ready());
        }
        assert!(relay.hold_recent_client(&machine, &who).is_none());
        // It forgets them on the machine before it ends.
        machine.clients.lock().unwrap().remove("bob");
        drop(erasing);
        assert!(relay.hold_recent_client(&machine, &who).is_none());
    }

    const COMPUTER: &str = "machine-0001";
    const SPACE: &str = "space-0001";

    /// Ada's computer, shared with bob when `computer_shared`, provides
    /// carol's Space, always shared with him. Also returns his token.
    async fn a_shared_computer(computer_shared: bool) -> (Relay, String) {
        let issuer = crate::oidc::testing::FakeIssuer::new("https://auth.test/realms/cua");
        let dir = tempfile::tempdir().unwrap();
        let hub = Arc::new(cua_push::PushHub::new(
            cua_push::Registry::open(dir.path().join("push.json")).unwrap(),
            Arc::new(cua_push::MockProvider::new()),
        ));
        let relay = Relay::new(RelayConfig {
            oidc: Some(Arc::new(OidcValidator::with_jwks(
                crate::oidc::OidcConfig::new("https://auth.test/realms/cua"),
                issuer.jwks(),
            ))),
            device_enrollment: false,
            push: Some(crate::push_api::PushConfig::new(hub)),
            ..RelayConfig::default()
        });
        let bob = ["bob".to_owned()];
        let allow = computer_shared.then_some(&bob[..]);
        for (owner, id, allow) in [("ada", COMPUTER, allow), ("carol", SPACE, Some(&bob[..]))] {
            relay
                .register_machine(&person(owner), id, None, allow, true)
                .await
                .unwrap();
        }
        relay
            .directory
            .set_host(SPACE, Some(COMPUTER))
            .await
            .unwrap();
        (relay, issuer.token("bob", None, "cua-relay", 600))
    }

    fn ask(path: &str) -> http::request::Builder {
        axum::http::Request::builder().uri(format!("/m/{COMPUTER}{path}"))
    }

    /// Bob's call for the thread of carol's Space.
    fn ask_thread(token: &str) -> http::request::Builder {
        ask(THREAD_GRANT_PATHS[0])
            .method("POST")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(THREAD_SPACE_HEADER, SPACE)
    }

    /// The relay's answer, or `None` when the request reached the computer
    /// (which never answers).
    async fn refusal(
        relay: &Relay,
        reached: &mut tokio::sync::mpsc::Receiver<mux::MuxStream>,
        request: http::request::Builder,
    ) -> Option<StatusCode> {
        use tower::ServiceExt as _;
        let request = request.body(axum::body::Body::empty()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                biased;
                stream = reached.recv() => {
                    assert!(stream.is_some(), "the computer disconnected");
                    None
                }
                answer = relay.router().oneshot(request) => Some(answer.unwrap().status()),
            }
        })
        .await
        .expect("neither refused nor forwarded")
    }

    /// An erasure removes a computer's record before it disconnects it.
    #[tokio::test]
    async fn a_connected_computer_without_a_record_is_not_reached() {
        use base64::Engine as _;
        let claims = serde_json::json!({
            "s": "viewer", "r": "sess", "p": "bob", "n": "abc",
            "e": (assertion::now_secs() + 600) * 1000,
        });
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
        let ticket = format!("/media?ticket=v1.{claims}.c2ln");
        for (removed, erasing) in [(true, false), (true, true), (false, true)] {
            let what = format!("removed: {removed}, erasing: {erasing}");
            // Not shared with bob for the thread call: his role on the
            // computer would answer it before the Space's does.
            let (shared, _) = a_shared_computer(true).await;
            let (relay, bob) = a_shared_computer(false).await;
            let mut at_shared = connect(&shared, COMPUTER, "ada");
            let mut at_relay = connect(&relay, COMPUTER, "ada");
            for path in ["/media?sig=abc", &ticket] {
                let reached = refusal(&shared, &mut at_shared, ask(path)).await;
                assert_eq!(reached, None, "{path}");
            }
            let reached = refusal(&relay, &mut at_relay, ask_thread(&bob)).await;
            assert_eq!(reached, None, "thread");
            let audited = relay.audit_kinds("ada");

            let _erasing = erasing.then(|| (shared.begin_erase("ada"), relay.begin_erase("ada")));
            if removed {
                shared.directory.remove(COMPUTER).await.unwrap();
                relay.directory.remove(COMPUTER).await.unwrap();
            }
            for path in ["/media?sig=abc", &ticket] {
                let refused = refusal(&shared, &mut at_shared, ask(path)).await;
                assert_eq!(refused, Some(StatusCode::BAD_GATEWAY), "{what}: {path}");
            }
            let refused = refusal(&relay, &mut at_relay, ask_thread(&bob)).await;
            assert_eq!(refused, Some(StatusCode::FORBIDDEN), "{what}: thread");
            for relay in [&shared, &relay] {
                assert!(relay.machine(COMPUTER).is_some(), "{what}: disconnected");
                assert!(relay.audit_kinds("").is_empty(), "{what}: audit log");
            }
            assert_eq!(relay.audit_kinds("ada"), audited, "{what}: audit log");
        }
    }

    /// A caller cannot find out which computers exist, or are being erased,
    /// by asking them for a thread.
    #[tokio::test]
    async fn a_thread_call_is_refused_alike_whether_the_computer_exists() {
        use tower::ServiceExt as _;
        const UNSHARED_COMPUTER: &str = "machine-0002";
        const UNKNOWN_COMPUTER: &str = "machine-0003";
        const OTHER_HOST: &str = "machine-0004";
        const UNSHARED_SPACE: &str = "space-0002";
        const UNKNOWN_SPACE: &str = "space-0003";

        let (relay, bob) = a_shared_computer(false).await;
        for (owner, id) in [
            ("dave", UNSHARED_COMPUTER),
            ("dave", OTHER_HOST),
            ("carol", UNSHARED_SPACE),
        ] {
            relay
                .register_machine(&person(owner), id, None, None, true)
                .await
                .unwrap();
        }
        relay
            .directory
            .set_host(UNSHARED_SPACE, Some(OTHER_HOST))
            .await
            .unwrap();
        let mut reached = connect(&relay, COMPUTER, "ada");
        // The shared Space's thread is reached until the erasure starts.
        let answer = refusal(&relay, &mut reached, ask_thread(&bob)).await;
        assert_eq!(answer, None);
        let audited = || ["", "ada", "bob", "carol", "dave"].map(|a| relay.audit_kinds(a));
        let before = audited();
        let _erasing = relay.begin_erase("ada");

        let ask = |computer: &str, path: &str, grpc: bool, space: Option<&str>| {
            let mut request = axum::http::Request::builder()
                .uri(format!("/m/{computer}{path}"))
                .method("POST")
                .header(header::AUTHORIZATION, format!("Bearer {bob}"));
            if grpc {
                request = request.header(header::CONTENT_TYPE, "application/grpc");
            }
            if let Some(space) = space {
                request = request.header(THREAD_SPACE_HEADER, space);
            }
            let answer = relay
                .router()
                .oneshot(request.body(axum::body::Body::empty()).unwrap());
            async {
                let (head, body) = tokio::time::timeout(Duration::from_secs(10), answer)
                    .await
                    .expect("forwarded")
                    .unwrap()
                    .into_parts();
                let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                // Every header, `x-cua-relay-error` and the gRPC ones included.
                (head.status, head.headers, body)
            }
        };
        let thread = THREAD_GRANT_PATHS[0];
        let not_provided = |space| format!("relay:{space} is not a Space this computer provides");
        let cases = [
            (thread, Some(SPACE), not_provided(SPACE)),
            (thread, Some(UNSHARED_SPACE), not_provided(UNSHARED_SPACE)),
            (
                thread,
                Some(UNKNOWN_SPACE),
                format!(
                    "relay:{UNKNOWN_SPACE} is not shared with your account, so its thread is \
                     not either"
                ),
            ),
            (
                "/other",
                Some(SPACE),
                format!(
                    "this computer is not shared with your account; relay:{SPACE} being shared \
                     with you reaches only its thread here, not /other"
                ),
            ),
            (
                thread,
                None,
                "this computer is not shared with your account".to_owned(),
            ),
        ];
        // First with the erased computer's record, then without it.
        for removed in [false, true] {
            if removed {
                relay.directory.remove(COMPUTER).await.unwrap();
            }
            for (path, space, message) in &cases {
                for grpc in [false, true] {
                    let what = format!("removed: {removed}, {path}, {space:?}, grpc: {grpc}");
                    let unshared = ask(UNSHARED_COMPUTER, path, grpc, *space).await;
                    if grpc {
                        assert_eq!(unshared.0, StatusCode::OK, "{what}");
                        assert_eq!(unshared.1["grpc-status"], "7", "{what}");
                    } else {
                        assert_eq!(unshared.0, StatusCode::FORBIDDEN, "{what}");
                        assert_eq!(unshared.2, message.as_bytes(), "{what}");
                    }
                    let unknown = ask(UNKNOWN_COMPUTER, path, grpc, *space).await;
                    assert_eq!(unknown, unshared, "{what}: unknown");
                    let erasing = ask(COMPUTER, path, grpc, *space).await;
                    assert_eq!(erasing, unshared, "{what}: erasing");
                }
            }
        }
        assert!(reached.try_recv().is_err(), "forwarded");
        assert_eq!(audited(), before, "audit log");
        assert!(relay.grants.machines().is_empty());
    }

    #[tokio::test]
    async fn a_space_whose_owner_is_erased_grants_no_thread() {
        let (relay, bob) = a_shared_computer(false).await;
        let mut reached = connect(&relay, COMPUTER, "ada");
        let refused = refusal(&relay, &mut reached, ask_thread(&bob)).await;
        assert_eq!(refused, None);
        let erasing = relay.begin_erase("carol");
        let refused = refusal(&relay, &mut reached, ask_thread(&bob)).await;
        assert_eq!(refused, Some(StatusCode::FORBIDDEN));
        // An erasure that gave up lets go of the Space.
        drop(erasing);
        let refused = refusal(&relay, &mut reached, ask_thread(&bob)).await;
        assert_eq!(refused, None);
    }

    /// The upgrade outlives the request that presented the machine token.
    #[tokio::test]
    async fn a_computer_does_not_join_while_its_owner_is_erased() {
        let relay = relay(None);
        let id = "machine-0001";
        let (_, token) = relay
            .register_machine(&person("ada"), id, None, None, true)
            .await
            .unwrap();
        let credential = JoinCredential {
            registrant: Registrant::Account("ada".into()),
            token_sha256: Some(crate::directory::hash_token(&token)),
        };
        let join = || {
            let machines = relay.machines.lock().unwrap();
            relay
                .check_join(&machines, id, &credential)
                .map_err(|r| (r.status, r.message))
        };
        assert_eq!(join(), Ok(()));
        let erasing = relay.begin_erase("ada");
        let refused = (StatusCode::UNAUTHORIZED, crate::erasure::ERASED);
        assert_eq!(join(), Err(refused));
        drop(erasing);
        assert_eq!(join(), Ok(()));
    }

    /// A machine on a static token has no directory record, yet its share
    /// links keep naming it.
    #[tokio::test]
    async fn a_static_machine_keeps_the_share_label_it_uses() {
        use tokio_util::compat::TokioAsyncReadCompatExt as _;
        const LABEL: &str = "0123456789abcdef";
        let relay = relay(Some("m.share.example"));
        let id = format!("{LABEL}0000");
        let (a, _b) = tokio::io::duplex(64);
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let (handle, driver) = mux::spawn(
            a.compat(),
            yamux::Mode::Client,
            tx,
            mux::MAX_STREAMS,
            mux::DEFAULT_WINDOW_BYTES,
        );
        relay.machines.lock().unwrap().insert(
            id.clone(),
            Arc::new(Machine {
                id: id.clone(),
                registrant: Registrant::Static(0),
                token_sha256: None,
                version: "0.0.0".into(),
                phone_support: false,
                connected_at: SystemTime::now(),
                generation: 1,
                handle,
                counters: Arc::default(),
                active: AtomicU32::new(0),
                last_heartbeat: Mutex::new(Instant::now()),
                abort: driver.abort_handle(),
                clients_cut: Mutex::default(),
                user_cuts: Mutex::default(),
                clients: Mutex::default(),
            }),
        );
        let ada = Identity {
            user: "ada".into(),
            account: "ada".into(),
            email: None,
            name: None,
            auth_time: None,
            issued_at: None,
            mfa: false,
            azp: None,
            orgs: Vec::new(),
        };
        let other = format!("{LABEL}ffff");
        let host = format!("saaaa1111bbbb2222-{LABEL}.m.share.example");
        let serves = || relay.share_origin(&host).map(|(_, id)| id);
        assert_eq!(serves().as_ref(), Some(&id));
        assert!(matches!(
            relay.register_machine(&ada, &other, None, None, true).await,
            Err(DirectoryError::Conflict(_))
        ));
        assert_eq!(serves().as_ref(), Some(&id));

        // Once it is gone the label can be registered, and the record wins
        // over a static machine that derives the same one.
        let machine = relay.machines.lock().unwrap().remove(&id).unwrap();
        assert_eq!(serves(), None);
        relay
            .register_machine(&ada, &other, None, None, true)
            .await
            .unwrap();
        relay.machines.lock().unwrap().insert(id, machine);
        assert_eq!(serves(), Some(other));
    }

    /// A static join that lands after the registration route's early check:
    /// the registration itself must refuse, and leave no record.
    #[tokio::test]
    async fn an_account_cannot_register_an_id_a_static_token_just_joined() {
        use tokio_util::compat::TokioAsyncReadCompatExt as _;
        let relay = relay(None);
        let id = "machine-0001";
        let (a, _b) = tokio::io::duplex(64);
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let (handle, driver) = mux::spawn(
            a.compat(),
            yamux::Mode::Client,
            tx,
            mux::MAX_STREAMS,
            mux::DEFAULT_WINDOW_BYTES,
        );
        relay.machines.lock().unwrap().insert(
            id.into(),
            Arc::new(Machine {
                id: id.into(),
                registrant: Registrant::Static(0),
                token_sha256: None,
                version: "0.0.0".into(),
                phone_support: false,
                connected_at: SystemTime::now(),
                generation: 1,
                handle,
                counters: Arc::default(),
                active: AtomicU32::new(0),
                last_heartbeat: Mutex::new(Instant::now()),
                abort: driver.abort_handle(),
                clients_cut: Mutex::default(),
                user_cuts: Mutex::default(),
                clients: Mutex::default(),
            }),
        );
        let ada = Identity {
            user: "ada".into(),
            account: "ada".into(),
            email: None,
            name: None,
            auth_time: None,
            issued_at: None,
            mfa: false,
            azp: None,
            orgs: Vec::new(),
        };
        let refused = relay.register_machine(&ada, id, None, None, true).await;
        assert!(
            matches!(refused, Err(DirectoryError::Conflict(_))),
            "{refused:?}"
        );
        assert!(relay.directory.get(id).is_none());
        relay.drop_machine(id);
        assert_eq!(relay.machine_ids(), [id], "not an account's to drop");

        relay.machines.lock().unwrap().remove(id);
        relay
            .register_machine(&ada, id, None, None, true)
            .await
            .unwrap();
        assert!(relay.directory.get(id).is_some());
    }

    #[test]
    fn cors_origins_parsing_accepts_exact_origins_and_rejects_wildcards() {
        assert!(CorsOrigins::parse("").unwrap().is_empty());
        assert!(CorsOrigins::parse(" , , ").unwrap().is_empty());
        let parsed = CorsOrigins::parse(
            "https://live.cua.ai, https://live.staging.cua.ai, http://localhost:5173, http://[::1]:8080, https://live.cua.ai",
        )
        .unwrap();
        assert_eq!(parsed.len(), 4);
        assert!(parsed.contains("https://live.cua.ai"));
        assert!(parsed.contains("https://live.staging.cua.ai"));
        assert!(parsed.contains("http://localhost:5173"));
        assert!(parsed.contains("http://[::1]:8080"));
        assert!(!parsed.contains("http://live.cua.ai"));
        assert!(!parsed.contains("https://live.cua.ai.evil.example"));
        assert!(!parsed.contains("https://LIVE.CUA.AI"));
        // Default ports and uppercase config host/scheme canonicalize to RFC 6454 form.
        let canonical = CorsOrigins::parse("HTTPS://Live.Cua.AI:443").unwrap();
        assert!(canonical.contains("https://live.cua.ai"));
        for bad in [
            "*",
            "https://live.cua.ai, *",
            "https://*.cua.ai",
            "https://live.cua.ai/*",
            "null",
            "live.cua.ai",
            "https://",
            "https://live.cua.ai:",
            "https://live.cua.ai/",
            "https://live.cua.ai/path",
            "https://live.cua.ai?x=1",
            "https://live.cua.ai#frag",
            "https://user:pass@live.cua.ai",
            "wss://live.cua.ai",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "https://live.cua.ai\r\nX-Evil: 1",
            "https://live.cua.ai evil",
        ] {
            assert!(CorsOrigins::parse(bad).is_err(), "{bad:?}");
        }
        let wildcard_err = CorsOrigins::parse("*").unwrap_err();
        assert!(wildcard_err.contains("wildcard"), "{wildcard_err}");
    }

    #[test]
    fn vary_origin_is_merged_without_duplicates() {
        let mut h = HeaderMap::new();
        ensure_vary_origin(&mut h);
        assert_eq!(h.get(header::VARY).unwrap(), "Origin");
        ensure_vary_origin(&mut h);
        assert_eq!(h.get(header::VARY).unwrap(), "Origin");

        let mut existing = HeaderMap::new();
        existing.insert(header::VARY, "Accept-Encoding".parse().unwrap());
        ensure_vary_origin(&mut existing);
        assert_eq!(
            existing.get(header::VARY).unwrap(),
            "Accept-Encoding, Origin"
        );

        let mut lower = HeaderMap::new();
        lower.insert(header::VARY, "accept-encoding, origin".parse().unwrap());
        ensure_vary_origin(&mut lower);
        assert_eq!(lower.get(header::VARY).unwrap(), "accept-encoding, origin");
    }

    #[test]
    fn machine_cookies_are_stripped() {
        let mut h = HeaderMap::new();
        h.append(
            header::SET_COOKIE,
            "a=1; Domain=example.com".parse().unwrap(),
        );
        h.append(header::SET_COOKIE, "b=2".parse().unwrap());
        h.insert(header::CONTENT_TYPE, "application/grpc".parse().unwrap());
        harden_machine_response(&mut h, "/tunnel", false);
        assert!(h.get(header::SET_COOKIE).is_none());
        assert_eq!(h.get(header::CONTENT_TYPE).unwrap(), "application/grpc");
    }

    #[test]
    fn a_machine_cannot_widen_a_service_worker_scope() {
        let mut h = HeaderMap::new();
        h.insert("service-worker-allowed", "/".parse().unwrap());
        h.insert("service-worker", "active".parse().unwrap());
        harden_machine_response(&mut h, "/anything", false);
        assert!(h.get("service-worker-allowed").is_none());
        assert!(h.get("service-worker").is_none());
    }

    #[test]
    fn a_machine_cannot_send_headers_that_reach_past_its_response() {
        let isolated = ShareCtx {
            kind: crate::share_web::ShareKind::Public,
            sid: "a".repeat(40),
            isolated: true,
            host: "p.m.example.test".into(),
        };
        let shared = ShareCtx {
            isolated: false,
            ..isolated.clone()
        };
        for (path, share) in [
            ("/files/a", None),
            ("/viewer/index.html", None),
            ("/share/pub/x/", Some(&shared)),
            ("/share/pub/x/", Some(&isolated)),
        ] {
            let mut h = HeaderMap::new();
            for (name, value) in [
                ("clear-site-data", "\"*\""),
                (
                    "nel",
                    r#"{"report_to":"x","max_age":9,"include_subdomains":true}"#,
                ),
                ("report-to", r#"{"group":"x","max_age":9,"endpoints":[]}"#),
                ("strict-transport-security", "max-age=9; includeSubDomains"),
                ("alt-svc", "h3=\":443\""),
            ] {
                h.insert(name, value.parse().unwrap());
            }
            h.insert("x-app", "kept".parse().unwrap());
            harden_response(&mut h, path, share, false);
            for name in [
                "clear-site-data",
                "nel",
                "report-to",
                "strict-transport-security",
                "alt-svc",
            ] {
                assert!(!h.contains_key(name), "{name} on {path} {share:?}");
            }
            assert_eq!(h["x-app"], "kept");
        }
    }

    #[test]
    fn a_machine_cannot_replace_the_relays_policy() {
        for path in ["/files/a.json", "/cua.env.v1.X/Y", "/viewership"] {
            for phone in [false, true] {
                let mut h = HeaderMap::new();
                h.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
                for lax in ["default-src * 'unsafe-inline'", "script-src *"] {
                    h.append(header::CONTENT_SECURITY_POLICY, lax.parse().unwrap());
                }
                harden_machine_response(&mut h, path, phone);
                let sent: Vec<_> = h.get_all(header::CONTENT_SECURITY_POLICY).iter().collect();
                assert_eq!(sent, [MACHINE_CSP]);
                // Data keeps its type and is not turned into a download.
                assert_eq!(h[header::CONTENT_TYPE], "application/json");
                assert!(!h.contains_key(header::CONTENT_DISPOSITION));
            }
        }
    }

    #[test]
    fn documents_that_can_run_script_become_downloads() {
        let harden = |types: &[&str], disposition: Option<&str>| {
            let mut h = HeaderMap::new();
            for t in types {
                h.append(header::CONTENT_TYPE, t.parse().unwrap());
            }
            if let Some(d) = disposition {
                h.insert(header::CONTENT_DISPOSITION, d.parse().unwrap());
            }
            harden_machine_response(&mut h, "/files/x", false);
            h
        };
        for active in [
            &["text/html"][..],
            &["TEXT/HTML ; charset=utf-8"],
            &["text/html (comment)"],
            &["application/xhtml+xml"],
            &["image/svg+xml; charset=utf-8"],
            &["text/xml"],
            &["Application/XML"],
            &["application/xslt+xml"],
            &["text/xsl"],
            &["multipart/x-mixed-replace; boundary=b"],
            &["application/json, text/html"],
            &["application/json", "image/svg+xml"],
        ] {
            let h = harden(active, Some("inline"));
            let types: Vec<_> = h.get_all(header::CONTENT_TYPE).iter().collect();
            assert_eq!(types, ["application/octet-stream"], "{active:?}");
            assert_eq!(h[header::CONTENT_DISPOSITION], "attachment", "{active:?}");
            assert_eq!(h[header::CONTENT_SECURITY_POLICY], MACHINE_CSP);
            assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        }
        // A download keeps the file name the machine gave it.
        let named = "attachment; filename*=UTF-8''logo.svg";
        let h = harden(&["image/svg+xml"], Some(named));
        assert_eq!(h[header::CONTENT_DISPOSITION], named);
        for data in [
            "application/json",
            "application/grpc-web+proto",
            "application/octet-stream",
            "image/png",
            "text/plain; charset=utf-8",
            "video/mp4",
        ] {
            let h = harden(&[data], None);
            assert_eq!(h[header::CONTENT_TYPE], data);
            assert!(!h.contains_key(header::CONTENT_DISPOSITION), "{data}");
        }
    }

    #[test]
    fn only_the_known_viewer_may_answer_with_html() {
        let mut h = HeaderMap::new();
        h.insert(
            header::CONTENT_TYPE,
            "text/html; charset=utf-8".parse().unwrap(),
        );
        harden_machine_response(&mut h, "/phish?x=1", false);
        assert_eq!(
            h.get(header::CONTENT_TYPE).unwrap(),
            "application/octet-stream"
        );
        assert_eq!(h.get(header::CONTENT_DISPOSITION).unwrap(), "attachment");
        assert!(h.get(header::CONTENT_SECURITY_POLICY).is_some());
        assert_eq!(h.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(), "nosniff");

        // The known viewer keeps its HTML and its own CSP (not overwritten).
        let mut viewer = HeaderMap::new();
        viewer.insert(
            header::CONTENT_TYPE,
            "text/html; charset=utf-8".parse().unwrap(),
        );
        viewer.insert(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'self'".parse().unwrap(),
        );
        let mut phone_viewer = viewer.clone();
        harden_machine_response(&mut viewer, "/viewer/index.html", false);
        assert_eq!(
            viewer.get(header::CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        // Without phone support the machine's CSP is left as it is.
        assert_eq!(
            viewer.get(header::CONTENT_SECURITY_POLICY).unwrap(),
            "default-src 'self'"
        );
        // With it, the viewer runs sandboxed.
        harden_machine_response(&mut phone_viewer, "/viewer/index.html", true);
        // A machine cannot talk its way out: the word in a report URI, a lax
        // directive of its own, several spellings.
        for hostile in [
            "script-src 'unsafe-inline'; report-uri /sandbox",
            "default-src 'self'; sandbox allow-same-origin allow-scripts allow-top-navigation",
            "Sandbox allow-same-origin; script-src 'self'",
            "sandbox",
            "default-src 'self', sandbox allow-same-origin allow-scripts",
            "img-src *,sandbox allow-same-origin; script-src *, Sandbox allow-popups",
        ] {
            let mut h = HeaderMap::new();
            h.insert(header::CONTENT_TYPE, "text/html".parse().unwrap());
            h.insert(header::CONTENT_SECURITY_POLICY, hostile.parse().unwrap());
            harden_machine_response(&mut h, "/viewer/", true);
            let csp = h
                .get(header::CONTENT_SECURITY_POLICY)
                .unwrap()
                .to_str()
                .unwrap();
            for policy in csp.split(',') {
                let sandboxes: Vec<&str> = policy
                    .split(';')
                    .map(str::trim)
                    .filter(|d| d.to_ascii_lowercase().starts_with("sandbox"))
                    .collect();
                assert_eq!(sandboxes, ["sandbox allow-scripts"], "{hostile} -> {csp}");
            }
        }
        assert_eq!(
            phone_viewer.get(header::CONTENT_SECURITY_POLICY).unwrap(),
            "default-src 'self'; sandbox allow-scripts"
        );
        // Bare /viewer (no trailing slash) counts too.
        let mut bare = HeaderMap::new();
        bare.insert(header::CONTENT_TYPE, "text/html".parse().unwrap());
        harden_machine_response(&mut bare, "/viewer", false);
        assert_eq!(bare.get(header::CONTENT_TYPE).unwrap(), "text/html");
        // A path that merely starts with "/viewer" as a prefix of another
        // word does not count.
        let mut lookalike = HeaderMap::new();
        lookalike.insert(header::CONTENT_TYPE, "text/html".parse().unwrap());
        harden_machine_response(&mut lookalike, "/viewership", false);
        assert_eq!(
            lookalike.get(header::CONTENT_TYPE).unwrap(),
            "application/octet-stream"
        );
    }
}

#[cfg(test)]
mod connection_tests {
    use super::*;
    use http_body_util::{BodyExt as _, Full};

    /// Longer than an idle connection is kept.
    const BUSY: Duration = Duration::from_secs(HEADER_READ_TIMEOUT.as_secs() * 2 + 2);

    /// More than the sockets between a client and the relay hold.
    const LARGE: usize = 64 << 20;

    async fn listen() -> (SocketAddr, CancellationToken, tokio_util::task::TaskTracker) {
        let router = Router::new()
            .route(
                "/late",
                get(|| async {
                    tokio::time::sleep(BUSY).await;
                    "late"
                }),
            )
            .route(
                "/stream",
                get(|| async {
                    Body::from_stream(futures_util::stream::unfold(0, |n| async move {
                        match n {
                            0 => {}
                            1 => tokio::time::sleep(BUSY).await,
                            _ => return None,
                        }
                        Some((Ok::<_, std::convert::Infallible>("part"), n + 1))
                    }))
                }),
            )
            .route("/large", get(|| async { vec![b'x'; LARGE] }))
            .route("/quick", get(|| async { "quick" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let closing = CancellationToken::new();
        let served = tokio_util::task::TaskTracker::new();
        let (stop, tracker) = (closing.clone(), served.clone());
        tokio::spawn(async move {
            while let Ok((tcp, remote)) = listener.accept().await {
                tracker.spawn(serve_connection(
                    tcp,
                    remote,
                    router.clone(),
                    stop.clone(),
                    crate::client_socket::KEEPALIVE,
                ));
            }
        });
        (addr, closing, served)
    }

    fn ask(addr: SocketAddr, path: &str) -> http::Request<Full<bytes::Bytes>> {
        http::Request::get(format!("http://{addr}{path}"))
            .header(header::HOST, addr.to_string())
            .body(Full::default())
            .unwrap()
    }

    /// An answer that takes longer than an idle connection is kept, to begin
    /// to end or to be read, arrives whole.
    #[tokio::test]
    async fn a_connection_with_a_request_open_is_not_idle() {
        let (addr, _closing, _) = listen().await;
        let get = |h2: bool, path: &'static str| async move {
            let io = TokioIo::new(tokio::net::TcpStream::connect(addr).await.unwrap());
            let response = if h2 {
                let (mut send, conn) =
                    hyper::client::conn::http2::handshake(hyper_util::rt::TokioExecutor::new(), io)
                        .await
                        .unwrap();
                tokio::spawn(conn);
                send.send_request(ask(addr, path)).await.unwrap()
            } else {
                let (mut send, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
                tokio::spawn(conn);
                send.send_request(ask(addr, path)).await.unwrap()
            };
            if path == "/large" {
                tokio::time::sleep(BUSY).await;
            }
            response.into_body().collect().await.unwrap().to_bytes()
        };
        let (a, b, c, d, e, f) = tokio::join!(
            get(false, "/late"),
            get(true, "/late"),
            get(false, "/stream"),
            get(true, "/stream"),
            get(false, "/large"),
            get(true, "/large")
        );
        assert_eq!((e.len(), f.len()), (LARGE, LARGE));
        assert_eq!((&a[..], &b[..]), (&b"late"[..], &b"late"[..]));
        assert_eq!((&c[..], &d[..]), (&b"partpart"[..], &b"partpart"[..]));
    }

    /// A client whose window is open and whose connection is full: what its
    /// stream is given waits here, and the stream budget counts on how much.
    #[tokio::test]
    async fn an_http2_response_nobody_takes_waits_in_a_bounded_buffer() {
        use std::convert::Infallible;
        const CHUNK: usize = 16 * 1024;
        const WINDOW: u32 = 16 << 20;
        let asked = Arc::new(tokio::sync::Notify::new());
        let given = Arc::new(AtomicU64::new(0));
        let (tell, count) = (asked.clone(), given.clone());
        let service = hyper::service::service_fn(move |_| {
            tell.notify_one();
            let count = count.clone();
            let body = futures_util::stream::repeat_with(move || {
                count.fetch_add(CHUNK as u64, Ordering::Relaxed);
                Ok::<_, Infallible>(vec![b'x'; CHUNK])
            });
            async { Ok::<_, Infallible>(Response::new(Body::from_stream(body))) }
        });
        let (client, mut near) = tokio::io::duplex(1024);
        let (mut far, relay) = tokio::io::duplex(1024);
        tokio::spawn(async move {
            let builder = client_http();
            let _ = builder.serve_connection(TokioIo::new(relay), service).await;
        });
        let (mut send, conn) =
            hyper::client::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new())
                .initial_stream_window_size(WINDOW)
                .initial_connection_window_size(WINDOW)
                .handshake(TokioIo::new(client))
                .await
                .unwrap();
        let _answer = send.send_request(ask("127.0.0.1:1".parse().unwrap(), "/"));
        tokio::spawn(conn);
        // Nothing gets through any more once it has asked.
        tokio::select! {
            biased;
            () = asked.notified() => {}
            _ = tokio::io::copy_bidirectional(&mut near, &mut far) => panic!("it ended"),
        }
        let (mut before, mut now) = (0, 0);
        while now == 0 || now != before {
            tokio::time::sleep(Duration::from_millis(100)).await;
            (before, now) = (now, given.load(Ordering::Relaxed));
        }
        // And what was being written, and the last that did not fit.
        let most = CLIENT_HTTP2_SEND_BYTES + 3 * CHUNK;
        assert!(now > 2 * CHUNK as u64, "{now}: its window is open");
        assert!(now <= most as u64, "{now} bytes wait for one stream");
    }

    /// A relay that stops does not wait for connections nobody is using.
    #[tokio::test]
    async fn idle_connections_end_at_once_when_the_relay_stops() {
        let (addr, closing, served) = listen().await;
        let io = TokioIo::new(tokio::net::TcpStream::connect(addr).await.unwrap());
        let (mut send, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
        tokio::spawn(conn);
        let response = send.send_request(ask(addr, "/quick")).await.unwrap();
        response.into_body().collect().await.unwrap();
        closing.cancel();
        served.close();
        tokio::time::timeout(Duration::from_secs(3), served.wait())
            .await
            .expect("the idle connection ended");
    }
}
