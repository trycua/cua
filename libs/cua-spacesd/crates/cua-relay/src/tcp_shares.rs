// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Public TCP shares: a raw TCP service in a Space (a game server, for
//! example a Minecraft Java server on 25565), reachable from anywhere at
//! `<relay tcp host>:<port>`, and through an SRV record at a name such as
//! `mc-1a2b3c4d.m.cua.sh`.
//!
//! Game protocols are plain TCP without TLS or SNI, so the host name cannot
//! route them: every share gets a port of its own from a fixed pool
//! (`CUA_RELAY_TCP_PORTS`, e.g. `26000-26063`).
//!
//! # Path of one connection
//!
//! 1. A client connects to an allocated port. In front of the pod, Traefik
//!    (a TCP entrypoint per port) prepends a PROXY protocol v2 header with
//!    the client's address when `CUA_RELAY_TCP_PROXY_PROTOCOL=on`.
//! 2. The relay checks the share's connection cap (a connection counts from
//!    the moment it is accepted), its lease and the per-address connection
//!    rate, then opens a WebSocket *through its own router* (an in-process
//!    HTTP connection) to the share's public path on the computer:
//!    `/share/pub/<token>/`. Everything a public link goes through applies unchanged: the computer must be an account
//!    machine that is sharing, the public-share rate limits, metering, a
//!    "stop sharing" cut.
//! 3. The computer's spacesd hands the WebSocket to the cua daemon's share
//!    gateway, which checks the token and splices it to the one Space port
//!    the share names (never the host, the LAN or another Space).
//! 4. Bytes flow as binary WebSocket messages, under the share's bandwidth
//!    cap.
//!
//! # Lifetime
//!
//! An allocation has a hard end (at most 24 h) and a lease the computer's
//! daemon renews (`POST …/keepalive`). A daemon that stops renewing (it
//! crashed, its machine is gone or cut off) loses the port when the lease
//! runs out. The reconcile sweep (at start and every
//! [`RECONCILE_INTERVAL`]) closes ports whose lease or end passed, whose
//! machine left the directory or stopped sharing, restarts listeners after
//! a relay restart, and makes the zone's tagged SRV records match the live
//! allocations exactly (creating missing ones, deleting any other record
//! with this relay's tag).
//!
//! # API (account mode)
//!
//! - `POST /v1/machines/{id}/tcp-shares`: allocate (owner, or the computer
//!   itself).
//! - `GET /v1/machines/{id}/tcp-shares`: the computer's allocations.
//! - `POST /v1/machines/{id}/tcp-shares/{port}/keepalive`: renew the lease.
//! - `DELETE /v1/machines/{id}/tcp-shares/{port}`: close it.
//!
//! Every open, close and expiry is an audit row in the owner's account log.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{FromRequestParts, Path, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures_util::{SinkExt as _, StreamExt as _};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio_tungstenite::tungstenite::Message;

use crate::api::{error, Caller};
use crate::client_socket::ClientSocket;
use crate::devices::AuditEvent;
use crate::erasure::Holds;
use crate::persist::Durable;
use crate::server::{ClientConnection, Registrant, Relay};
use crate::viewer::Recent;

/// How often the reconcile sweep runs.
pub const RECONCILE_INTERVAL: Duration = Duration::from_secs(30);

/// Target ports a TCP share may never expose: remote shells and desktops,
/// game-server consoles (Minecraft RCON), container and cluster control
/// planes, and databases. The daemon refuses them too; this is the
/// relay's own copy of the rule.
pub const REFUSED_TARGET_PORTS: &[u16] = &[
    22, 23, 2375, 2376, 3306, 3389, 5432, 5900, 5901, 6379, 6443, 10250, 25575, 27017,
];

/// Once one side of a connection closed it, the other one has this long to
/// finish.
const CLOSE_LINGER: Duration = Duration::from_secs(30);

/// The largest WebSocket message taken from a share's computer (its gateway
/// sends at most 32 KiB). A message is held whole in memory, for every
/// connection of the share.
const MAX_SHARE_MESSAGE: usize = 256 * 1024;

/// The share token's length (hex), as for public links.
const TOKEN_LEN: usize = 40;

/// Tag every DNS record this relay makes carries (with its SRV domain), so
/// the sweep only ever touches its own records.
const DNS_TAG: &str = "cua-relay tcp-share";

/// Configuration of public TCP shares. `None` in [`crate::server::RelayConfig`]
/// turns the feature off (the API answers 404).
#[derive(Debug, Clone)]
pub struct TcpShareConfig {
    /// First and last port of the pool (inclusive). `(0, 0)` lets the OS bind
    /// an ephemeral port per allocation (rejected by [`Self::parse_ports`]).
    pub ports: (u16, u16),
    /// Address the listeners bind (inside the pod).
    pub listen: IpAddr,
    /// The host clients connect to (`tcp.m.cua.sh`): the address shown to
    /// people and the SRV records' target.
    pub public_host: String,
    /// Expect a PROXY protocol v2 header first on every connection (from
    /// the TCP proxy in front), and take the client address from it.
    pub proxy_protocol: bool,
    /// Ports one account may hold at once.
    pub per_account: usize,
    /// Ports one computer may hold at once.
    pub per_machine: usize,
    /// New connections per second from one client address (all shares).
    pub conn_rps_per_ip: f64,
    /// Burst of new connections from one client address.
    pub conn_burst_per_ip: f64,
    /// Open connections one share carries at once.
    pub max_conns_per_share: u32,
    /// Bytes per second one share carries, both directions together.
    pub bytes_per_sec: u64,
    /// Longest allocation.
    pub max_ttl: Duration,
    /// How long an allocation lives without a keep-alive.
    pub lease: Duration,
    /// Domain the SRV names live under (`m.cua.sh`); `None`: no SRV records.
    pub srv_domain: Option<String>,
    /// Cloudflare zone and token for the SRV records.
    pub dns: Option<DnsConfig>,
    /// Edge mode (a share edge in the user's own cloud): the only machine
    /// is the user's cua daemon, joined with a static token
    /// (`CUA_RELAY_TOKENS` / `CUA_RELAY_TOKEN_FILE`), which also allocates
    /// ports with that token. No accounts, no directory.
    pub edge: bool,
}

impl Default for TcpShareConfig {
    fn default() -> Self {
        Self {
            ports: (26000, 26063),
            listen: IpAddr::from([0, 0, 0, 0]),
            public_host: String::new(),
            proxy_protocol: false,
            per_account: 2,
            per_machine: 4,
            conn_rps_per_ip: 2.0,
            conn_burst_per_ip: 10.0,
            max_conns_per_share: 64,
            bytes_per_sec: 4 << 20,
            max_ttl: Duration::from_secs(24 * 3600),
            lease: Duration::from_secs(10 * 60),
            srv_domain: None,
            dns: None,
            edge: false,
        }
    }
}

impl TcpShareConfig {
    /// Parses `26000-26063` (or one port).
    pub fn parse_ports(s: &str) -> Result<(u16, u16), String> {
        let s = s.trim();
        let (a, b) = s.split_once('-').unwrap_or((s, s));
        let a: u16 = a
            .trim()
            .parse()
            .map_err(|_| format!("{s:?}: not a port range"))?;
        let b: u16 = b
            .trim()
            .parse()
            .map_err(|_| format!("{s:?}: not a port range"))?;
        if a == 0 || b < a || b - a > 1023 {
            return Err(format!(
                "{s:?}: use first-last, at most 1024 ports, not including 0"
            ));
        }
        Ok((a, b))
    }
}

/// Cloudflare DNS access for SRV records (a token scoped to the zone).
#[derive(Clone)]
pub struct DnsConfig {
    /// Zone id.
    pub zone_id: String,
    /// API token (Zone Read, DNS Write on that zone only).
    pub token: String,
    /// API base (tests point it at a fake).
    pub api_base: String,
}

impl std::fmt::Debug for DnsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DnsConfig")
            .field("zone_id", &self.zone_id)
            .field("token", &"<redacted>")
            .field("api_base", &self.api_base)
            .finish()
    }
}

/// One allocated port.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Allocation {
    /// The public port.
    pub port: u16,
    /// Machine whose daemon serves it.
    pub machine: String,
    /// Account that owns the computer.
    pub owner: String,
    /// The share's token (the credential of its public path).
    pub token: String,
    /// The port inside the Space (audit and the refused-port rule).
    pub target_port: u16,
    /// SRV service (`minecraft`), when the share asked for a name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    /// The name people type (`mc-1a2b3c4d.m.cua.sh`), when there is an SRV
    /// record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub srv_name: Option<String>,
    /// A name for lists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Unix seconds.
    pub created: u64,
    /// The lease: closed after this unless renewed.
    pub lease_until: u64,
    /// The hard end (at most the relay's longest allocation).
    pub ends: u64,
    /// Who may connect (CIDRs; empty: anyone).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
    /// Drop connections whose Minecraft Java handshake does not name this
    /// share's address (`srv_name` or `host:port`'s host).
    #[serde(default)]
    pub check_host: bool,
    /// The most bytes the share may move (both ways); 0: no cap. Reaching
    /// it ends every connection and refuses new ones (the owner's daily
    /// data cap, which the daemon splits across its shares).
    #[serde(default)]
    pub max_bytes: u64,
}

/// The API's view of an allocation (no token).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AllocationView {
    /// Public port.
    pub port: u16,
    /// `host:port`.
    pub address: String,
    /// Public host.
    pub host: String,
    /// SRV name people type, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub srv_name: Option<String>,
    /// Port in the Space.
    pub target_port: u16,
    /// Name for lists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Unix seconds.
    pub created: u64,
    /// Unix seconds.
    pub lease_until: u64,
    /// Unix seconds.
    pub ends: u64,
    /// Open connections now.
    pub connections: u32,
    /// Who may connect (CIDRs; empty: anyone).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
    /// Bytes moved since the port opened (this relay run).
    #[serde(default)]
    pub bytes: u64,
    /// The share's data cap (0: none).
    #[serde(default)]
    pub max_bytes: u64,
}

/// Body of `POST /v1/machines/{id}/tcp-shares`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AllocateRequest {
    /// The share's token (40 hex), made by the daemon.
    pub token: String,
    /// Port in the Space.
    pub target_port: u16,
    /// Lifetime in seconds (default and maximum: the relay's longest).
    #[serde(default)]
    pub ttl_secs: Option<u64>,
    /// SRV service name (`minecraft`): also makes an SRV record.
    #[serde(default)]
    pub service: Option<String>,
    /// Name for lists.
    #[serde(default)]
    pub name: Option<String>,
    /// Who may connect (CIDRs, at most 32; empty: anyone).
    #[serde(default)]
    pub allow: Vec<String>,
    /// Check the Minecraft Java handshake's host (needs a `service` of
    /// `minecraft`).
    #[serde(default)]
    pub check_host: bool,
    /// The most bytes the share may move (0 or unset: no cap).
    #[serde(default)]
    pub max_bytes: Option<u64>,
}

#[derive(Default, Serialize, Deserialize)]
struct Persisted {
    allocations: Vec<Allocation>,
}

struct Bucket {
    tokens: f64,
    last: Instant,
}

/// A per-share byte budget shared by every connection of the share.
struct ByteBucket {
    rate: f64,
    tokens: Mutex<(f64, Instant)>,
    /// Bytes moved both ways since the port opened (the data cap).
    moved: std::sync::atomic::AtomicU64,
}

impl ByteBucket {
    fn new(rate: u64) -> Self {
        Self {
            rate: rate.max(1) as f64,
            tokens: Mutex::new((rate.max(1) as f64, Instant::now())),
            moved: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn moved(&self) -> u64 {
        self.moved.load(Ordering::Relaxed)
    }

    /// Counts `n` more bytes against the data cap `max` (0: no cap), in one
    /// step for all connections of the share. `false`: they would pass it, so
    /// the chunk is not carried at all and the share counts as full: no new
    /// connection is carried and the daemon sees the cap reached.
    fn reserve(&self, n: usize, max: u64) -> bool {
        let counted = self
            .moved
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |moved| {
                let after = moved.saturating_add(n as u64);
                (max == 0 || after <= max).then_some(after)
            })
            .is_ok();
        if !counted {
            self.moved.fetch_max(max, Ordering::Relaxed);
        }
        counted
    }

    /// Waits until `n` bytes may pass.
    async fn take(&self, n: usize) {
        let n = n as f64;
        loop {
            let wait = {
                let mut g = self.tokens.lock().expect("bytes");
                let now = Instant::now();
                let refill = now.duration_since(g.1).as_secs_f64() * self.rate;
                g.0 = (g.0 + refill).min(self.rate);
                g.1 = now;
                if g.0 >= n.min(self.rate) {
                    g.0 -= n;
                    return;
                }
                Duration::from_secs_f64(((n.min(self.rate) - g.0) / self.rate).max(0.001))
            };
            tokio::time::sleep(wait).await;
        }
    }
}

struct Live {
    task: tokio::task::AbortHandle,
    connections: Arc<AtomicU32>,
    bytes: Arc<ByteBucket>,
    /// Cancelled when the allocation closes: ends every connection.
    cut: tokio_util::sync::CancellationToken,
}

/// The relay's TCP shares.
pub struct TcpShares {
    config: TcpShareConfig,
    /// The allocations file, written off the request path.
    file: crate::persist::StateFile,
    allocations: Mutex<BTreeMap<u16, Allocation>>,
    live: Mutex<HashMap<u16, Live>>,
    /// New connections by [`client_network`].
    per_ip: Mutex<Recent<IpAddr, Bucket>>,
    /// Held by the DNS pass that runs: two at once would each create the
    /// records the other is about to.
    dns_pass: tokio::sync::Mutex<()>,
    /// A DNS pass waits to start; it will see every change made until then.
    dns_queued: AtomicBool,
    http: reqwest::Client,
}

fn now_secs() -> u64 {
    crate::assertion::now_secs()
}

struct ValidatedAllocate {
    token: String,
    service: Option<String>,
    allow: Vec<String>,
    name: Option<String>,
    ttl: u64,
}

fn pool_exhausted() -> (StatusCode, String) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "every public TCP port of this relay is in use; try again later".to_owned(),
    )
}

impl TcpShares {
    /// Opens the allocations file (`<state>.tcp.json`), when there is one.
    pub fn open(config: TcpShareConfig, file: Option<PathBuf>) -> std::io::Result<Self> {
        let mut allocations = BTreeMap::new();
        if let Some(path) = &file {
            match std::fs::read(path) {
                Ok(bytes) => {
                    let p: Persisted = serde_json::from_slice(&bytes).map_err(|e| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("{}: {e}", path.display()),
                        )
                    })?;
                    for a in p.allocations {
                        allocations.insert(a.port, a);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(Self {
            config,
            // A failed write is logged (store `tcp_shares`), as before.
            file: crate::persist::StateFile::new(file, "tcp_shares", Default::default()),
            allocations: Mutex::new(allocations),
            live: Mutex::default(),
            per_ip: Mutex::default(),
            dns_pass: tokio::sync::Mutex::default(),
            dns_queued: AtomicBool::new(false),
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(3))
                .timeout(Duration::from_secs(15))
                .build()
                .unwrap_or_default(),
        })
    }

    /// The configuration.
    pub fn config(&self) -> &TcpShareConfig {
        &self.config
    }

    /// Queues the allocations file (written by the writer thread: the
    /// allocations lock is never held across the disk).
    fn save(&self, allocations: &BTreeMap<u16, Allocation>) -> Durable {
        if !self.file.is_persisted() {
            return Durable::ready();
        }
        let body = Persisted {
            allocations: allocations.values().cloned().collect(),
        };
        self.file.replace(move |out| {
            serde_json::to_writer_pretty(&mut *out, &body).map_err(std::io::Error::other)
        })
    }

    /// Account deletion: closes the shares of `owner`'s computers. The file is
    /// rewritten every call, so a retry after a failed write finishes the job.
    /// Returns how many there were.
    #[cfg(feature = "hosted")]
    pub(crate) async fn erase_account(&self, owner: &str) -> std::io::Result<usize> {
        let mut closed = 0;
        for a in self.list().into_iter().filter(|a| a.owner == owner) {
            closed += usize::from(
                self.remove_and_stop(a.port, |cur| cur.owner == owner)
                    .is_some(),
            );
        }
        let saved = self.save(&self.allocations.lock().expect("allocations"));
        saved.await?;
        Ok(closed)
    }

    /// Waits until the allocations file holds every write queued so far
    /// (shutdown, tests).
    pub fn flush_blocking(&self, timeout: Duration) -> bool {
        self.file.flush_blocking(timeout)
    }

    /// Current allocations.
    pub fn list(&self) -> Vec<Allocation> {
        self.allocations
            .lock()
            .expect("allocations")
            .values()
            .cloned()
            .collect()
    }

    fn view(&self, a: &Allocation) -> AllocationView {
        let (connections, bytes) = self
            .live
            .lock()
            .expect("live")
            .get(&a.port)
            .map(|l| (l.connections.load(Ordering::Relaxed), l.bytes.moved()))
            .unwrap_or((0, 0));
        AllocationView {
            port: a.port,
            address: format!("{}:{}", self.config.public_host, a.port),
            host: self.config.public_host.clone(),
            srv_name: a.srv_name.clone(),
            target_port: a.target_port,
            name: a.name.clone(),
            created: a.created,
            lease_until: a.lease_until,
            ends: a.ends,
            connections,
            allow: a.allow.clone(),
            bytes,
            max_bytes: a.max_bytes,
        }
    }

    /// Takes one new connection from the network `ip` is in; `false` when it
    /// is over its rate.
    fn admit_ip(&self, ip: IpAddr) -> bool {
        let rate = self.config.conn_rps_per_ip;
        let burst = self.config.conn_burst_per_ip;
        let now = Instant::now();
        let mut g = self.per_ip.lock().expect("per ip");
        let b = g.entry(client_network(ip), || Bucket {
            tokens: burst,
            last: now,
        });
        b.tokens = (b.tokens + now.duration_since(b.last).as_secs_f64() * rate).min(burst);
        b.last = now;
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    fn validate_allocate(
        &self,
        req: &AllocateRequest,
    ) -> Result<ValidatedAllocate, (StatusCode, String)> {
        let bad = |m: &str| (StatusCode::BAD_REQUEST, m.to_owned());
        if req.token.len() != TOKEN_LEN || !req.token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(bad("token must be 40 hex characters"));
        }
        if req.target_port == 0 {
            return Err(bad("target_port must be 1-65535"));
        }
        if REFUSED_TARGET_PORTS.contains(&req.target_port) {
            return Err((
                StatusCode::FORBIDDEN,
                format!(
                    "port {} is an admin or remote-access port and cannot be shared publicly",
                    req.target_port
                ),
            ));
        }
        let service = match req.service.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(s) if valid_service(s) => Some(s.to_ascii_lowercase()),
            Some(_) => return Err(bad("service must be 1-15 of a-z, 0-9 and -")),
        };
        if req.allow.len() > 32 {
            return Err(bad("at most 32 allowlist entries"));
        }
        let mut allow = Vec::with_capacity(req.allow.len());
        for c in &req.allow {
            match normalize_cidr(c) {
                Some(n) => allow.push(n),
                None => return Err(bad("allow takes addresses or CIDRs (203.0.113.0/24)")),
            }
        }
        if req.check_host && service.as_deref() != Some("minecraft") {
            return Err(bad(
                "check_host is for Minecraft Java shares (service minecraft)",
            ));
        }
        let max_ttl = self.config.max_ttl.as_secs();
        let ttl = req.ttl_secs.unwrap_or(max_ttl).clamp(60, max_ttl);
        let name = req
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(|n| n.chars().take(64).collect());
        Ok(ValidatedAllocate {
            token: req.token.to_ascii_lowercase(),
            service,
            allow,
            name,
            ttl,
        })
    }

    fn check_quota(
        &self,
        g: &BTreeMap<u16, Allocation>,
        machine: &str,
        owner: &str,
        token: &str,
    ) -> Result<(), (StatusCode, String)> {
        if g.values().any(|a| a.token == token) {
            return Err((
                StatusCode::CONFLICT,
                "this share already has a port".to_owned(),
            ));
        }
        let by_owner = g.values().filter(|a| a.owner == owner).count();
        if by_owner >= self.config.per_account {
            return Err((
                StatusCode::TOO_MANY_REQUESTS,
                format!(
                    "your account already has {by_owner} public TCP shares open (the limit is {}); stop one first",
                    self.config.per_account
                ),
            ));
        }
        let by_machine = g.values().filter(|a| a.machine == machine).count();
        if by_machine >= self.config.per_machine {
            return Err((
                StatusCode::TOO_MANY_REQUESTS,
                format!(
                    "this computer already has {by_machine} public TCP shares open (the limit is {})",
                    self.config.per_machine
                ),
            ));
        }
        Ok(())
    }

    fn build_allocation(
        &self,
        machine: &str,
        owner: &str,
        port: u16,
        req: &AllocateRequest,
        v: &ValidatedAllocate,
    ) -> Allocation {
        let now = now_secs();
        let srv_name = match (&v.service, &self.config.srv_domain) {
            (Some(s), Some(domain)) => Some(format!(
                "{}-{}.{domain}",
                short_service(s),
                hex::encode(rand::random::<[u8; 4]>())
            )),
            _ => None,
        };
        Allocation {
            port,
            machine: machine.to_owned(),
            owner: owner.to_owned(),
            token: v.token.clone(),
            target_port: req.target_port,
            service: v.service.clone(),
            srv_name,
            name: v.name.clone(),
            created: now,
            lease_until: (now + self.config.lease.as_secs()).min(now + v.ttl),
            ends: now + v.ttl,
            allow: v.allow.clone(),
            check_host: req.check_host,
            max_bytes: req.max_bytes.unwrap_or(0),
        }
    }

    /// Allocates a port for `machine` (owned by `owner`).
    pub fn allocate(
        &self,
        machine: &str,
        owner: &str,
        req: &AllocateRequest,
    ) -> Result<Allocation, (StatusCode, String)> {
        let v = self.validate_allocate(req)?;
        let mut g = self.allocations.lock().expect("allocations");
        self.check_quota(&g, machine, owner, &v.token)?;
        let (first, last) = self.config.ports;
        if first == 0 {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "TCP share port 0 requires binding a listener".to_owned(),
            ));
        }
        let free: Vec<u16> = (first..=last).filter(|p| !g.contains_key(p)).collect();
        if free.is_empty() {
            return Err(pool_exhausted());
        }
        // A random free port, so a port number says nothing about when (or
        // whether) a share was made.
        let port = free[rand::random::<u32>() as usize % free.len()];
        let a = self.build_allocation(machine, owner, port, req, &v);
        g.insert(port, a.clone());
        self.save(&g).detach();
        Ok(a)
    }

    /// Renews the lease of `port` (machine `machine`).
    pub fn keepalive(&self, machine: &str, port: u16) -> Option<Allocation> {
        let mut g = self.allocations.lock().expect("allocations");
        let a = g.get_mut(&port).filter(|a| a.machine == machine)?;
        a.lease_until = (now_secs() + self.config.lease.as_secs()).min(a.ends);
        let a = a.clone();
        self.save(&g).detach();
        Some(a)
    }

    /// Removes the allocation of `port` from the table and stops its listener
    /// and connections, if `still` says it is the one the caller means: since
    /// the caller looked, the port may have been closed and given to someone
    /// else's share.
    /// Locks `allocations` then `live` (same order as `commit_bound` and
    /// `start_listener`) so a concurrent listener attach cannot outlive removal.
    fn remove_and_stop(
        &self,
        port: u16,
        still: impl FnOnce(&Allocation) -> bool,
    ) -> Option<Allocation> {
        let mut g = self.allocations.lock().expect("allocations");
        if !still(g.get(&port)?) {
            return None;
        }
        let a = g.remove(&port)?;
        self.save(&g).detach();
        let live = self.live.lock().expect("live").remove(&port);
        drop(g);
        if let Some(l) = live {
            l.cut.cancel();
            l.task.abort();
        }
        Some(a)
    }
}

/// A service name as RFC 6335 has it (DNS refuses a record with another one):
/// a letter somewhere, and hyphens only between other characters.
fn valid_service(s: &str) -> bool {
    (1..=15).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && s.bytes().any(|b| b.is_ascii_lowercase())
        && s.split('-').all(|part| !part.is_empty())
}

/// The short label prefix of a service (`minecraft` -> `mc`).
fn short_service(s: &str) -> &str {
    match s {
        "minecraft" => "mc",
        "terraria" => "tr",
        other => &other[..other.len().min(8)],
    }
}

// ---- Listeners -------------------------------------------------------------

/// Starts the listeners of every allocation and the reconcile sweep. Called
/// when the relay starts serving (never in standby).
pub fn spawn(relay: &Relay) {
    let Some(tcp) = relay.tcp.clone() else {
        return;
    };
    let relay = relay.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(RECONCILE_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            reconcile(&relay, &tcp).await;
        }
    });
}

/// One pass of the reconcile sweep (see the module docs).
pub async fn reconcile(relay: &Relay, tcp: &Arc<TcpShares>) {
    let now = now_secs();
    let mut ended = Vec::new();
    for a in tcp.list() {
        let reason = if a.ends <= now {
            Some("ended")
        } else if a.lease_until <= now {
            Some("lease_lapsed")
        } else if tcp.config.edge {
            // No directory on an edge: the lease is the computer's word.
            None
        } else {
            match relay.directory.get(&a.machine) {
                None => Some("machine_removed"),
                Some(r) if r.owner.id != a.owner => Some("machine_changed_owner"),
                Some(r) if relay.directory.is_detached(&r) => Some("machine_removed"),
                Some(r) if !r.sharing => Some("sharing_stopped"),
                Some(_) => None,
            }
        };
        if let Some(reason) = reason {
            ended.push((a, reason));
        }
    }
    for (a, reason) in ended {
        // An erasure of its owner closes it without a word in the audit log.
        let close = async {
            if relay.erasures.hold(&[&a.owner], Holds::Owner).is_ok()
                // Not if it changed since: renewed, or another share by now.
                && tcp.remove_and_stop(a.port, |cur| *cur == a).is_some()
            {
                audit(relay, &a, "tcp_share_closed", reason);
            }
        };
        let _ = relay.erasures.run(close).await;
    }
    // Listeners for every allocation (after a restart, or one that failed).
    for a in tcp.list() {
        let running = tcp.live.lock().expect("live").contains_key(&a.port);
        if !running {
            start_listener(relay, tcp, &a).await;
        }
    }
    // Not awaited: a slow DNS API must not keep ended shares open.
    request_dns_pass(tcp);
}

fn spawn_listener(
    relay: &Relay,
    tcp: &Arc<TcpShares>,
    port: u16,
    listener: tokio::net::TcpListener,
) -> Live {
    let connections = Arc::new(AtomicU32::new(0));
    let bytes = Arc::new(ByteBucket::new(tcp.config.bytes_per_sec));
    let cut = tokio_util::sync::CancellationToken::new();
    let (relay2, tcp2, conns2, bytes2, cut2) = (
        relay.clone(),
        tcp.clone(),
        connections.clone(),
        bytes.clone(),
        cut.clone(),
    );
    let task = tokio::spawn(async move {
        loop {
            let (stream, peer) = match listener.accept().await {
                Ok(v) => v,
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            };
            // Counted before it has said anything: a connection that never
            // does costs the relay a socket like any other.
            let Some(guard) = ConnGuard::take(&conns2, tcp2.config.max_conns_per_share) else {
                continue;
            };
            let (relay, tcp, bytes, cut) =
                (relay2.clone(), tcp2.clone(), bytes2.clone(), cut2.clone());
            tokio::spawn(async move {
                let _guard = guard;
                // Closing the share ends the connection wherever it is, also
                // while it is still being set up.
                tokio::select! {
                    biased;
                    _ = cut.cancelled() => {}
                    _ = serve_connection(relay, tcp, port, stream, peer, bytes, &cut) => {}
                }
            });
        }
    })
    .abort_handle();
    Live {
        task,
        connections,
        bytes,
        cut,
    }
}

async fn start_listener(relay: &Relay, tcp: &Arc<TcpShares>, a: &Allocation) {
    let addr = SocketAddr::new(tcp.config.listen, a.port);
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!(port = a.port, error = %e, "tcp shares: cannot listen (retried next sweep)");
            return;
        }
    };
    let g = tcp.allocations.lock().expect("allocations");
    let still_same = g
        .get(&a.port)
        .is_some_and(|cur| cur.token == a.token && cur.created == a.created);
    if !still_same {
        return;
    }
    let mut live = tcp.live.lock().expect("live");
    if live.contains_key(&a.port) {
        return;
    }
    live.insert(a.port, spawn_listener(relay, tcp, a.port, listener));
}

enum Commit {
    Added(Allocation),
    Taken(tokio::net::TcpListener),
}

#[allow(clippy::too_many_arguments)]
fn commit_bound(
    relay: &Relay,
    tcp: &Arc<TcpShares>,
    machine: &str,
    owner: &str,
    req: &AllocateRequest,
    v: &ValidatedAllocate,
    port: u16,
    listener: tokio::net::TcpListener,
) -> Result<Commit, (StatusCode, String)> {
    let mut g = tcp.allocations.lock().expect("allocations");
    tcp.check_quota(&g, machine, owner, &v.token)?;
    let mut live = tcp.live.lock().expect("live");
    if g.contains_key(&port) || live.contains_key(&port) {
        return Ok(Commit::Taken(listener));
    }
    let a = tcp.build_allocation(machine, owner, port, req, v);
    g.insert(port, a.clone());
    tcp.save(&g).detach();
    live.insert(port, spawn_listener(relay, tcp, port, listener));
    Ok(Commit::Added(a))
}

/// Validates the request, binds a live listener, and records the allocation and
/// listener together so `reconcile` never races on the same port and a port
/// already bound elsewhere on the host is skipped rather than returned as 201.
async fn allocate_and_listen(
    relay: &Relay,
    tcp: &Arc<TcpShares>,
    machine: &str,
    owner: &str,
    req: &AllocateRequest,
) -> Result<Allocation, (StatusCode, String)> {
    let v = tcp.validate_allocate(req)?;
    let ephemeral = tcp.config.ports == (0, 0);
    let candidates = {
        let g = tcp.allocations.lock().expect("allocations");
        tcp.check_quota(&g, machine, owner, &v.token)?;
        if ephemeral {
            Vec::new()
        } else {
            let (first, last) = tcp.config.ports;
            let mut free: Vec<u16> = (first..=last)
                .filter(|p| *p != 0 && !g.contains_key(p))
                .collect();
            if free.is_empty() {
                return Err(pool_exhausted());
            }
            // Shuffle so a port number says nothing about when (or whether) a
            // share was made, and so occupied ports on the host are skipped.
            use rand::seq::SliceRandom as _;
            free.shuffle(&mut rand::thread_rng());
            free
        }
    };
    if ephemeral {
        // Hold any collided listeners across attempts so the OS hands out a
        // distinct port if an un-listening persisted allocation occupies one.
        let mut held = Vec::new();
        for _ in 0..8 {
            let listener = tokio::net::TcpListener::bind(SocketAddr::new(tcp.config.listen, 0))
                .await
                .map_err(|e| {
                    tracing::warn!(error = %e, "tcp shares: cannot bind ephemeral listener");
                    pool_exhausted()
                })?;
            let port = listener
                .local_addr()
                .map_err(|e| {
                    tracing::warn!(error = %e, "tcp shares: cannot read bound listener address");
                    pool_exhausted()
                })?
                .port();
            match commit_bound(relay, tcp, machine, owner, req, &v, port, listener)? {
                Commit::Added(a) => return Ok(a),
                Commit::Taken(listener) => held.push(listener),
            }
        }
        return Err(pool_exhausted());
    }
    bind_candidates(relay, tcp, machine, owner, req, &v, candidates).await
}

async fn bind_candidates(
    relay: &Relay,
    tcp: &Arc<TcpShares>,
    machine: &str,
    owner: &str,
    req: &AllocateRequest,
    v: &ValidatedAllocate,
    candidates: Vec<u16>,
) -> Result<Allocation, (StatusCode, String)> {
    for port in candidates {
        let addr = SocketAddr::new(tcp.config.listen, port);
        let listener = match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(port, error = %e, "tcp shares: cannot listen; trying another port");
                continue;
            }
        };
        if let Commit::Added(a) = commit_bound(relay, tcp, machine, owner, req, v, port, listener)?
        {
            return Ok(a);
        }
    }
    Err(pool_exhausted())
}

/// Decrements the share's connection count when a connection ends.
struct ConnGuard(Arc<AtomicU32>);

impl ConnGuard {
    /// Counts one more connection; `None` when the share has `max` already.
    fn take(connections: &Arc<AtomicU32>, max: u32) -> Option<Self> {
        connections
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < max).then_some(n + 1)
            })
            .ok()
            .map(|_| Self(connections.clone()))
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// What the connection rate counts a client as: an IPv4 address (also when
/// written as IPv4-mapped IPv6), or the /64 of an IPv6 one, all of which a
/// single host can use.
fn client_network(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => IpAddr::from((u128::from(v6) >> 64 << 64).to_be_bytes()),
        v4 => v4,
    }
}

async fn serve_connection(
    relay: Relay,
    tcp: Arc<TcpShares>,
    port: u16,
    mut stream: tokio::net::TcpStream,
    peer: SocketAddr,
    bytes: Arc<ByteBucket>,
    cut: &tokio_util::sync::CancellationToken,
) {
    let mut client = if tcp.config.proxy_protocol {
        match tokio::time::timeout(Duration::from_secs(5), read_proxy_v2(&mut stream)).await {
            Ok(Ok(Some(addr))) => addr,
            Ok(Ok(None)) => peer,
            // A connection without the header did not come through the
            // proxy in front: refuse it.
            _ => return,
        }
    } else {
        peer
    };
    // An allowlist names IPv4 clients by their IPv4 address.
    client.set_ip(client.ip().to_canonical());
    if !tcp.admit_ip(client.ip()) {
        return;
    }
    let Some(a) = tcp
        .allocations
        .lock()
        .expect("allocations")
        .get(&port)
        .cloned()
    else {
        return;
    };
    let now = now_secs();
    if a.lease_until <= now || a.ends <= now {
        return;
    }
    // Over its data cap: no new connections.
    if a.max_bytes > 0 && bytes.moved() >= a.max_bytes {
        return;
    }
    // The share's allowlist, on the real client address.
    if !a.allow.is_empty() && !a.allow.iter().any(|c| in_cidr(c, client.ip())) {
        return;
    }
    // A Minecraft share only takes connections that dialed its address.
    let mut first = Vec::new();
    if a.check_host {
        let mut expected = vec![tcp.config.public_host.clone()];
        if let Some(n) = &a.srv_name {
            expected.push(n.clone());
        }
        let read = async {
            let mut buf = [0u8; 256];
            loop {
                match crate::mc_handshake::parse(&first) {
                    crate::mc_handshake::Handshake::NeedMore => {}
                    other => return other,
                }
                match stream.read(&mut buf).await {
                    Ok(0) | Err(_) => return crate::mc_handshake::Handshake::NotMinecraft,
                    Ok(n) => first.extend_from_slice(&buf[..n]),
                }
            }
        };
        match tokio::time::timeout(Duration::from_secs(5), read).await {
            Ok(crate::mc_handshake::Handshake::Host(h))
                if crate::mc_handshake::matches(&h, &expected) => {}
            _ => return,
        }
    }
    // Ends the relay's side of it with this function: the copy to the computer
    // would wait for one that does not read, and never see its client go.
    let connection = tokio_util::sync::CancellationToken::new();
    let _ends = connection.clone().drop_guard();
    let ws = match open_machine_socket(&relay, &a, client, ClientConnection(connection)).await {
        Ok(ws) => ws,
        Err(e) => {
            tracing::debug!(port, error = %e, "tcp shares: could not reach the share");
            return;
        }
    };
    let (io, gone) = ClientSocket::watch(stream, relay.config.client_keepalive);
    tokio::select! {
        () = splice(io, ws, bytes, cut, first, a.max_bytes, CLOSE_LINGER) => {}
        () = gone.cancelled() => {}
    }
}

/// Whether `ip` is in `cidr` (`a.b.c.d/n`, IPv6 too).
fn in_cidr(cidr: &str, ip: IpAddr) -> bool {
    let Some((net, len)) = cidr.split_once('/') else {
        return false;
    };
    let (Ok(net), Ok(len)) = (net.parse::<IpAddr>(), len.parse::<u32>()) else {
        return false;
    };
    match (net, ip) {
        (IpAddr::V4(n), IpAddr::V4(i)) => {
            let mask = if len == 0 {
                0
            } else {
                u32::MAX << (32 - len.min(32))
            };
            u32::from(n) & mask == u32::from(i) & mask
        }
        (IpAddr::V6(n), IpAddr::V6(i)) => {
            let mask = if len == 0 {
                0
            } else {
                u128::MAX << (128 - len.min(128))
            };
            u128::from(n) & mask == u128::from(i) & mask
        }
        _ => false,
    }
}

/// `a.b.c.d/n` or a bare address (as `/32` or `/128`); `None` when invalid.
fn normalize_cidr(s: &str) -> Option<String> {
    let s = s.trim();
    let (ip, len) = match s.split_once('/') {
        Some((ip, len)) => (ip, Some(len)),
        None => (s, None),
    };
    let ip: IpAddr = ip.parse().ok()?;
    let max = if ip.is_ipv4() { 32 } else { 128 };
    let len: u8 = match len {
        Some(l) => l.parse().ok().filter(|l| *l <= max)?,
        None => max,
    };
    let (ip, len) = crate::proxies::unmap_block(ip, len);
    Some(format!("{ip}/{len}"))
}

/// Reads a PROXY protocol v2 header. `Ok(None)`: a LOCAL command (a health
/// check of the proxy itself); the peer address stands.
async fn read_proxy_v2(stream: &mut tokio::net::TcpStream) -> std::io::Result<Option<SocketAddr>> {
    const SIG: [u8; 12] = [
        0x0D, 0x0A, 0x0D, 0x0A, 0x00, 0x0D, 0x0A, 0x51, 0x55, 0x49, 0x54, 0x0A,
    ];
    let mut head = [0u8; 16];
    stream.read_exact(&mut head).await?;
    if head[..12] != SIG || head[12] >> 4 != 2 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "no PROXY v2 header",
        ));
    }
    let len = u16::from_be_bytes([head[14], head[15]]) as usize;
    if len > 512 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "PROXY header too long",
        ));
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).await?;
    let command = head[12] & 0x0F;
    if command == 0 {
        return Ok(None);
    }
    Ok(match head[13] {
        // TCP over IPv4: src(4) dst(4) sport(2) dport(2).
        0x11 if body.len() >= 12 => Some(SocketAddr::new(
            IpAddr::from([body[0], body[1], body[2], body[3]]),
            u16::from_be_bytes([body[8], body[9]]),
        )),
        // TCP over IPv6: src(16) dst(16) sport(2) dport(2).
        0x21 if body.len() >= 36 => {
            let mut ip = [0u8; 16];
            ip.copy_from_slice(&body[..16]);
            Some(SocketAddr::new(
                IpAddr::from(ip),
                u16::from_be_bytes([body[32], body[33]]),
            ))
        }
        _ => None,
    })
}

type MachineSocket = tokio_tungstenite::WebSocketStream<tokio::io::DuplexStream>;

/// A WebSocket to the share's public path on its machine, made through the
/// relay's own router over an in-process connection, so every rule of a
/// public link applies (see the module docs). `client` is the address the
/// router sees (rate limits, logs).
async fn open_machine_socket(
    relay: &Relay,
    a: &Allocation,
    client: SocketAddr,
    connection: ClientConnection,
) -> Result<MachineSocket, String> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

    let (ours, theirs) = tokio::io::duplex(256 * 1024);
    let ended = connection.0.clone().cancelled_owned();
    let router = relay
        .router()
        .layer(axum::Extension(axum::extract::ConnectInfo(client)))
        .layer(axum::Extension(connection));
    tokio::spawn(async move {
        let service = hyper_util::service::TowerToHyperService::new(router);
        let served = hyper::server::conn::http1::Builder::new()
            .serve_connection(hyper_util::rt::TokioIo::new(theirs), service)
            .with_upgrades();
        tokio::select! {
            _ = served => {}
            () = ended => {}
        }
    });
    // The computer's own origin when the relay has a host domain (path mode
    // on the main origin would be redirected for a request without an
    // account header), else path mode.
    let url = match relay.config.host_domain.as_deref() {
        Some(domain) => format!("ws://{}.{domain}/share/pub/{}/", a.machine, a.token),
        None => format!("ws://relay.internal/m/{}/share/pub/{}/", a.machine, a.token),
    };
    let mut request = url
        .into_client_request()
        .map_err(|e| format!("request: {e}"))?;
    request.headers_mut().insert(
        "x-cua-share-transport",
        axum::http::HeaderValue::from_static("tcp"),
    );
    let (ws, response) = tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::client_async_with_config(
            request,
            ours,
            Some(tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
                max_message_size: Some(MAX_SHARE_MESSAGE),
                max_frame_size: Some(MAX_SHARE_MESSAGE),
                ..Default::default()
            }),
        ),
    )
    .await
    .map_err(|_| "the share did not answer in time".to_string())?
    .map_err(|e| format!("handshake: {e}"))?;
    if response.status() != StatusCode::SWITCHING_PROTOCOLS {
        return Err(format!("the share answered {}", response.status()));
    }
    Ok(ws)
}

/// Copies bytes between the client's TCP connection and the share's
/// WebSocket until either side closes; the other one then has `linger` to
/// finish. Cancels `cut` when the share reaches its data cap; the caller ends
/// every connection on it.
async fn splice(
    stream: impl AsyncRead + AsyncWrite,
    ws: MachineSocket,
    bytes: Arc<ByteBucket>,
    cut: &tokio_util::sync::CancellationToken,
    first: Vec<u8>,
    max_bytes: u64,
    linger: Duration,
) {
    let (mut tcp_read, mut tcp_write) = tokio::io::split(stream);
    let (mut ws_write, mut ws_read) = ws.split();
    let up_bytes = bytes.clone();
    let from_client = &mut tcp_read;
    // The data cap: every connection of the share ends once it is reached.
    let watch_bytes = bytes.clone();
    let over_cap = async move {
        if max_bytes == 0 {
            return std::future::pending::<()>().await;
        }
        loop {
            if watch_bytes.moved() >= max_bytes {
                return;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    };
    let up = async move {
        // What was read to check the handshake goes first.
        if !first.is_empty() {
            if !up_bytes.reserve(first.len(), max_bytes) {
                cut.cancel();
                return;
            }
            up_bytes.take(first.len()).await;
            if ws_write.send(Message::Binary(first)).await.is_err() {
                return;
            }
        }
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            let n = match from_client.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            // A chunk that would pass the cap is not carried: the share ends.
            if !up_bytes.reserve(n, max_bytes) {
                cut.cancel();
                break;
            }
            up_bytes.take(n).await;
            if ws_write
                .send(Message::Binary(buf[..n].to_vec()))
                .await
                .is_err()
            {
                break;
            }
        }
        let _ = ws_write.close().await;
    };
    let down = async move {
        while let Some(Ok(msg)) = ws_read.next().await {
            let data = match msg {
                Message::Binary(d) => d,
                Message::Close(_) => break,
                _ => continue,
            };
            if !bytes.reserve(data.len(), max_bytes) {
                cut.cancel();
                break;
            }
            bytes.take(data.len()).await;
            if tcp_write.write_all(&data).await.is_err() {
                break;
            }
        }
        let _ = tcp_write.shutdown().await;
    };
    let share_closed = tokio::select! {
        _ = down => true,
        _ = async {
            up.await;
            tokio::time::sleep(linger).await;
        } => false,
        _ = over_cap => {
            tracing::info!("tcp shares: a share reached its data cap");
            cut.cancel();
            false
        }
    };
    if share_closed {
        // What the client still sends can go nowhere, but is read until it
        // closes too: closing a socket with unread bytes resets it, and the
        // client could lose the last thing the share said.
        let mut rest = [0u8; 4096];
        let drain = async { while matches!(tcp_read.read(&mut rest).await, Ok(n) if n > 0) {} };
        let _ = tokio::time::timeout(linger, drain).await;
    }
}

// ---- DNS -------------------------------------------------------------------

#[derive(Deserialize)]
struct CfList {
    #[serde(default)]
    result: Vec<CfRecord>,
    #[serde(default)]
    result_info: Option<CfInfo>,
    success: bool,
    #[serde(default)]
    errors: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct CfInfo {
    total_pages: u32,
}

#[derive(Deserialize, Clone)]
struct CfRecord {
    id: String,
    name: String,
    #[serde(default)]
    comment: Option<String>,
    #[serde(default)]
    data: Option<serde_json::Value>,
}

/// The tag of this relay's records: the tag plus its SRV domain, so a
/// relay for another environment never touches this one's records in the same zone.
fn dns_tag(srv_domain: &str) -> String {
    format!("{DNS_TAG} {srv_domain}")
}

/// Whether a record's `comment` (`<tag> <port>`) carries exactly `tag`: the
/// domain of another relay may begin like this one's.
fn is_tagged(comment: &str, tag: &str) -> bool {
    comment
        .strip_prefix(tag)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}

/// The SRV owner name for an allocation (`_minecraft._tcp.mc-….m.cua.sh`).
fn srv_owner(a: &Allocation) -> Option<String> {
    Some(format!(
        "_{}._tcp.{}",
        a.service.as_deref()?,
        a.srv_name.as_deref()?
    ))
}

/// Starts a DNS pass in the background. Passes run one at a time, and at most
/// one waits: opening and closing shares in a loop costs the DNS API no more.
fn request_dns_pass(tcp: &Arc<TcpShares>) {
    if tcp.config.dns.is_none() || tcp.dns_queued.swap(true, Ordering::SeqCst) {
        return;
    }
    let tcp = tcp.clone();
    tokio::spawn(async move {
        let _pass = tcp.dns_pass.lock().await;
        tcp.dns_queued.store(false, Ordering::SeqCst);
        if let Err(e) = reconcile_dns(&tcp).await {
            tracing::warn!(error = %e, "tcp shares: DNS update failed (retried next sweep)");
        }
    });
}

/// The API's answer to one change, as an error unless it was made.
async fn dns_changed(response: reqwest::Result<reqwest::Response>) -> Result<(), String> {
    let response = response.map_err(|e| e.to_string())?;
    let status = response.status();
    let body: serde_json::Value = response
        .json()
        .await
        .map_err(|e| format!("HTTP {status}: {e}"))?;
    if body.get("success").and_then(serde_json::Value::as_bool) == Some(true) {
        return Ok(());
    }
    let errors = body.get("errors").cloned().unwrap_or_default();
    Err(format!("HTTP {status}: {errors}"))
}

/// Makes the zone's records of this relay match the live allocations. A record
/// that cannot be changed does not keep the others from it: they are other
/// people's shares.
async fn reconcile_dns(tcp: &TcpShares) -> Result<(), String> {
    let (Some(dns), Some(domain)) = (&tcp.config.dns, &tcp.config.srv_domain) else {
        return Ok(());
    };
    let tag = dns_tag(domain);
    let mut existing: Vec<CfRecord> = Vec::new();
    let mut page = 1u32;
    loop {
        let url = format!(
            "{}/zones/{}/dns_records?type=SRV&per_page=500&page={page}",
            dns.api_base, dns.zone_id
        );
        let r: CfList = tcp
            .http
            .get(&url)
            .bearer_auth(&dns.token)
            .send()
            .await
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        if !r.success {
            return Err(format!("list: {:?}", r.errors));
        }
        existing.extend(
            r.result
                .into_iter()
                .filter(|rec| rec.comment.as_deref().is_some_and(|c| is_tagged(c, &tag))),
        );
        let pages = r.result_info.map(|i| i.total_pages).unwrap_or(1);
        if page >= pages {
            break;
        }
        page += 1;
    }
    let want: HashMap<String, Allocation> = tcp
        .list()
        .into_iter()
        .filter_map(|a| Some((srv_owner(&a)?, a)))
        .collect();
    let mut failed: Vec<String> = Vec::new();
    // Delete what no live allocation explains (closed shares, a crash
    // between allocate and close, a port that moved).
    for rec in &existing {
        let keep = want.get(&rec.name).is_some_and(|a| {
            rec.data
                .as_ref()
                .and_then(|d| d.get("port"))
                .and_then(serde_json::Value::as_u64)
                == Some(a.port as u64)
        });
        if !keep {
            let url = format!(
                "{}/zones/{}/dns_records/{}",
                dns.api_base, dns.zone_id, rec.id
            );
            let sent = tcp.http.delete(&url).bearer_auth(&dns.token).send().await;
            if let Err(e) = dns_changed(sent).await {
                failed.push(format!("delete {}: {e}", rec.name));
            }
        }
    }
    let present: std::collections::HashSet<&str> = existing
        .iter()
        .filter(|r| want.contains_key(&r.name))
        .map(|r| r.name.as_str())
        .collect();
    for (name, a) in &want {
        if present.contains(name.as_str()) {
            continue;
        }
        let body = serde_json::json!({
            "type": "SRV",
            "name": name,
            "ttl": 60,
            "proxied": false,
            "comment": format!("{tag} {}", a.port),
            "data": {
                "priority": 0,
                "weight": 5,
                "port": a.port,
                "target": tcp.config.public_host,
            },
        });
        let url = format!("{}/zones/{}/dns_records", dns.api_base, dns.zone_id);
        let request = tcp.http.post(&url).bearer_auth(&dns.token).json(&body);
        if let Err(e) = dns_changed(request.send().await).await {
            failed.push(format!("create {name}: {e}"));
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(failed.join("; "))
    }
}

// ---- API -------------------------------------------------------------------

/// The API routes (the feature off: every route answers 404).
pub(crate) fn routes() -> Router<Relay> {
    Router::new()
        .route(
            "/v1/machines/{id}/tcp-shares",
            get(list_route).post(allocate_route),
        )
        .route("/v1/machines/{id}/tcp-shares/{port}", delete(close_route))
        .route(
            "/v1/machines/{id}/tcp-shares/{port}/keepalive",
            post(keepalive_route),
        )
}

#[allow(clippy::result_large_err)] // axum's Response is the route error everywhere here.
fn feature(relay: &Relay) -> Result<Arc<TcpShares>, Response> {
    relay.tcp.clone().ok_or_else(|| {
        error(
            StatusCode::NOT_FOUND,
            "public TCP shares are not available on this relay",
        )
    })
}

enum TcpCaller {
    Edge,
    Relay(Box<Caller>),
}

struct TcpAuth {
    tcp: Arc<TcpShares>,
    caller: TcpCaller,
}

impl FromRequestParts<Relay> for TcpAuth {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &Relay) -> Result<Self, Self::Rejection> {
        let tcp = feature(state)?;
        let caller = if tcp.config.edge {
            verify_edge_token(state, &parts.headers)?;
            TcpCaller::Edge
        } else {
            let caller = crate::api::caller(state, &parts.headers).await?;
            caller.require_device()?;
            TcpCaller::Relay(Box::new(caller))
        };
        Ok(Self { tcp, caller })
    }
}

impl TcpAuth {
    /// The computer's owner account, when the caller is its owner (from an
    /// enrolled device), the computer itself, or a joined edge machine.
    #[allow(clippy::result_large_err)] // axum's Response is the route error everywhere here.
    fn owner_of(&self, relay: &Relay, id: &str) -> Result<(String, Option<String>), Response> {
        match &self.caller {
            TcpCaller::Edge => {
                if relay.machine(id).is_none() {
                    return Err(error(
                        StatusCode::NOT_FOUND,
                        "that computer is not joined to this edge",
                    ));
                }
                Ok(("edge".into(), Some("machine".into())))
            }
            TcpCaller::Relay(caller) => {
                let record = relay
                    .directory
                    .get(id)
                    .ok_or_else(|| error(StatusCode::NOT_FOUND, "no such computer"))?;
                match caller.as_ref() {
                    Caller::Machine(m) if m.id == id => {}
                    Caller::Machine(_) => {
                        return Err(error(
                            StatusCode::FORBIDDEN,
                            "computer token for another computer",
                        ))
                    }
                    Caller::Account(who, _) => {
                        if who.account != record.owner.id {
                            // Not the owner: indistinguishable from a missing machine
                            // unless it is shared with the caller.
                            return Err(error(StatusCode::FORBIDDEN, "only the owner can do this"));
                        }
                    }
                }
                Ok((record.owner.id.clone(), caller.actor()))
            }
        }
    }
}

impl TcpAuth {
    /// [`Self::owner_of`] for a call that opens, renews or closes a share: a
    /// phone must have signed in just now, as for the rest of the account's
    /// control plane.
    #[allow(clippy::result_large_err)] // axum's Response is the route error everywhere here.
    fn owner_to_change(
        &self,
        relay: &Relay,
        id: &str,
    ) -> Result<(String, Option<String>), Response> {
        if let TcpCaller::Relay(caller) = &self.caller {
            caller.phone_needs_recent_sign_in(relay)?;
        }
        self.owner_of(relay, id)
    }
}

/// On an edge: the caller must hold the edge's static token.
#[allow(clippy::result_large_err)] // axum's Response is the route error everywhere here.
fn verify_edge_token(relay: &Relay, headers: &HeaderMap) -> Result<(), Response> {
    use subtle::ConstantTimeEq as _;
    let token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    let known = relay
        .config
        .tokens
        .iter()
        .any(|t| bool::from(t.as_bytes().ct_eq(token.as_bytes())));
    if token.is_empty() || !known {
        return Err(error(
            StatusCode::UNAUTHORIZED,
            "missing or wrong edge token",
        ));
    }
    Ok(())
}

fn audit(relay: &Relay, a: &Allocation, kind: &str, detail: &str) {
    let host = relay
        .tcp
        .as_ref()
        .map(|t| t.config.public_host.clone())
        .unwrap_or_default();
    relay.devices.audit(
        &a.owner,
        AuditEvent::new(kind)
            .machine(&a.machine)
            .subject(match &a.srv_name {
                Some(n) => format!("{host}:{} ({n})", a.port),
                None => format!("{host}:{}", a.port),
            })
            .detail(format!(
                "space port {}{}; {detail}",
                a.target_port,
                a.service
                    .as_deref()
                    .map(|s| format!(", {s}"))
                    .unwrap_or_default()
            )),
    );
}

async fn allocate_route(
    State(relay): State<Relay>,
    auth: TcpAuth,
    Path(id): Path<String>,
    Json(req): Json<AllocateRequest>,
) -> Response {
    let (owner, actor) = match auth.owner_to_change(&relay, &id) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let tcp = auth.tcp;
    // Only machines that joined as the account (not static-token machines)
    // carry public shares.
    if let Some(m) = relay.machine(&id).filter(|_| !tcp.config.edge) {
        if !matches!(&m.registrant, Registrant::Account(o) if o == &owner) {
            return error(
                StatusCode::FORBIDDEN,
                "this computer cannot carry public shares",
            );
        }
    }
    let a = match allocate_and_listen(&relay, &tcp, &id, &owner, &req).await {
        Ok(a) => a,
        Err((status, message)) => return error(status, message),
    };
    audit(
        &relay,
        &a,
        "tcp_share_opened",
        &format!("by {}", actor.as_deref().unwrap_or("owner")),
    );
    // The SRV record is made in the background; the sweep retries it.
    request_dns_pass(&tcp);
    (StatusCode::CREATED, Json(tcp.view(&a))).into_response()
}

async fn list_route(State(relay): State<Relay>, auth: TcpAuth, Path(id): Path<String>) -> Response {
    if let Err(r) = auth.owner_of(&relay, &id) {
        return r;
    }
    let rows: Vec<AllocationView> = auth
        .tcp
        .list()
        .iter()
        .filter(|a| a.machine == id)
        .map(|a| auth.tcp.view(a))
        .collect();
    Json(serde_json::json!({ "shares": rows })).into_response()
}

async fn keepalive_route(
    State(relay): State<Relay>,
    auth: TcpAuth,
    Path((id, port)): Path<(String, u16)>,
) -> Response {
    if let Err(r) = auth.owner_to_change(&relay, &id) {
        return r;
    }
    match auth.tcp.keepalive(&id, port) {
        Some(a) => Json(auth.tcp.view(&a)).into_response(),
        None => error(
            StatusCode::NOT_FOUND,
            "no such TCP share (it may have ended)",
        ),
    }
}

async fn close_route(
    State(relay): State<Relay>,
    auth: TcpAuth,
    Path((id, port)): Path<(String, u16)>,
) -> Response {
    if let Err(r) = auth.owner_to_change(&relay, &id) {
        return r;
    }
    let tcp = auth.tcp;
    let Some(a) = tcp.remove_and_stop(port, |a| a.machine == id) else {
        return error(
            StatusCode::NOT_FOUND,
            "no such TCP share (it may have ended)",
        );
    };
    audit(&relay, &a, "tcp_share_closed", "stopped");
    request_dns_pass(&tcp);
    Json(serde_json::json!({ "closed": port })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shares(cfg: TcpShareConfig) -> TcpShares {
        TcpShares::open(cfg, None).unwrap()
    }

    fn req(token: char, port: u16) -> AllocateRequest {
        AllocateRequest {
            token: token.to_string().repeat(40),
            target_port: port,
            ttl_secs: None,
            service: Some("minecraft".into()),
            name: None,
            allow: Vec::new(),
            check_host: false,
            max_bytes: None,
        }
    }

    #[test]
    fn allowlists_and_host_checks_are_checked_at_allocation() {
        let t = shares(TcpShareConfig {
            public_host: "tcp.m.example".into(),
            srv_domain: Some("m.example".into()),
            ..TcpShareConfig::default()
        });
        let mut r = req('a', 25565);
        r.allow = vec!["203.0.113.0/24".into(), "198.51.100.7".into()];
        r.check_host = true;
        let a = t.allocate("m1", "ada", &r).unwrap();
        assert_eq!(a.allow, vec!["203.0.113.0/24", "198.51.100.7/32"]);
        assert!(a.check_host);
        let mut bad = req('b', 25565);
        bad.allow = vec!["not an address".into()];
        assert_eq!(
            t.allocate("m1", "ada", &bad).unwrap_err().0,
            StatusCode::BAD_REQUEST
        );
        let mut not_mc = req('c', 7777);
        not_mc.service = Some("terraria".into());
        not_mc.check_host = true;
        assert_eq!(
            t.allocate("m1", "ada", &not_mc).unwrap_err().0,
            StatusCode::BAD_REQUEST
        );
        let mut many = req('d', 25565);
        many.allow = (0..33).map(|i| format!("10.0.0.{i}")).collect();
        assert_eq!(
            t.allocate("m1", "ada", &many).unwrap_err().0,
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn cidrs_match_the_real_client_address() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(in_cidr("203.0.113.0/24", ip("203.0.113.9")));
        assert!(!in_cidr("203.0.113.0/24", ip("203.0.114.9")));
        assert!(in_cidr("0.0.0.0/0", ip("8.8.8.8")));
        assert!(in_cidr("2001:db8::/32", ip("2001:db8::7")));
        assert!(!in_cidr("2001:db8::/32", ip("203.0.113.9")));
        assert!(!in_cidr("garbage", ip("203.0.113.9")));
        assert_eq!(
            normalize_cidr("198.51.100.7").as_deref(),
            Some("198.51.100.7/32")
        );
        assert_eq!(normalize_cidr("10.0.0.0/33"), None);
        // An IPv4 client is known by its IPv4 address, however the block is written.
        let mapped = normalize_cidr("::ffff:203.0.113.0/120").unwrap();
        assert!(in_cidr(&mapped, ip("203.0.113.9")), "{mapped}");
        assert!(!in_cidr(&mapped, ip("203.0.114.9")), "{mapped}");
    }

    #[test]
    fn ports_parse() {
        assert_eq!(
            TcpShareConfig::parse_ports("26000-26063"),
            Ok((26000, 26063))
        );
        assert_eq!(TcpShareConfig::parse_ports("31000"), Ok((31000, 31000)));
        assert!(TcpShareConfig::parse_ports("0").is_err());
        assert!(TcpShareConfig::parse_ports("0-0").is_err());
        assert!(TcpShareConfig::parse_ports("0-10").is_err());
        assert!(TcpShareConfig::parse_ports("200-100").is_err());
        assert!(TcpShareConfig::parse_ports("1-5000").is_err());
    }

    #[test]
    fn allocations_respect_the_pool_the_limits_and_refused_ports() {
        let t = shares(TcpShareConfig {
            ports: (26000, 26002),
            public_host: "tcp.m.example".into(),
            srv_domain: Some("m.example".into()),
            per_account: 2,
            per_machine: 2,
            ..TcpShareConfig::default()
        });
        let a = t.allocate("m1", "ada", &req('a', 25565)).unwrap();
        assert!((26000..=26002).contains(&a.port));
        let srv = a.srv_name.clone().unwrap();
        assert!(
            srv.starts_with("mc-") && srv.ends_with(".m.example"),
            "{srv}"
        );
        assert_eq!(srv_owner(&a).unwrap(), format!("_minecraft._tcp.{srv}"));
        // The same share twice: refused.
        assert_eq!(
            t.allocate("m1", "ada", &req('a', 25565)).unwrap_err().0,
            StatusCode::CONFLICT
        );
        // Admin ports: refused.
        assert_eq!(
            t.allocate("m1", "ada", &req('b', 25575)).unwrap_err().0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            t.allocate("m1", "ada", &req('b', 22)).unwrap_err().0,
            StatusCode::FORBIDDEN
        );
        t.allocate("m2", "ada", &req('c', 7777)).unwrap();
        // Per account.
        assert_eq!(
            t.allocate("m3", "ada", &req('d', 7777)).unwrap_err().0,
            StatusCode::TOO_MANY_REQUESTS
        );
        // The pool runs out.
        t.allocate("m4", "bob", &req('e', 7777)).unwrap();
        assert_eq!(
            t.allocate("m5", "cy", &req('f', 7777)).unwrap_err().0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        // Ephemeral (0, 0) pools cannot allocate without binding a listener.
        let eph = shares(TcpShareConfig {
            ports: (0, 0),
            ..TcpShareConfig::default()
        });
        assert_eq!(
            eph.allocate("m1", "ada", &req('a', 25565)).unwrap_err().0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn allocate_and_listen_skips_occupied_ports_and_binds_ephemeral() {
        let relay = Relay::new(crate::server::RelayConfig::default());
        let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let busy = occupied.local_addr().unwrap().port();

        // A single-port pool whose port is already held must fail with 503 and
        // leave no allocation or live listener behind.
        let single = Arc::new(shares(TcpShareConfig {
            ports: (busy, busy),
            listen: IpAddr::from([127, 0, 0, 1]),
            ..TcpShareConfig::default()
        }));
        let err = allocate_and_listen(&relay, &single, "m1", "ada", &req('a', 7777))
            .await
            .unwrap_err();
        assert_eq!(err.0, StatusCode::SERVICE_UNAVAILABLE);
        assert!(single.list().is_empty());
        assert!(single.live.lock().unwrap().is_empty());

        // Trying `[busy, spare]` skips the occupied port first and binds `spare`
        // instead; retry if another process took `spare` before we bound it.
        let mut skipped = false;
        let r = req('a', 7777);
        for _ in 0..32 {
            let spare = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            if spare == busy {
                continue;
            }
            let pool = Arc::new(shares(TcpShareConfig {
                ports: (busy.min(spare), busy.max(spare)),
                listen: IpAddr::from([127, 0, 0, 1]),
                ..TcpShareConfig::default()
            }));
            let v = pool.validate_allocate(&r).unwrap();
            match bind_candidates(&relay, &pool, "m1", "ada", &r, &v, vec![busy, spare]).await {
                Ok(a) => {
                    assert_eq!(a.port, spare);
                    assert!(pool.live.lock().unwrap().contains_key(&spare));
                    assert!(pool.remove_and_stop(spare, |_| true).is_some());
                    assert!(pool.live.lock().unwrap().is_empty());
                    skipped = true;
                    break;
                }
                Err((status, _)) => assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE),
            }
        }
        assert!(
            skipped,
            "failed to bind a free spare port after skipping busy"
        );
        drop(occupied);

        // `(0, 0)` binds a non-zero OS-assigned port and attaches it atomically.
        let eph = Arc::new(shares(TcpShareConfig {
            ports: (0, 0),
            listen: IpAddr::from([127, 0, 0, 1]),
            ..TcpShareConfig::default()
        }));
        let a = allocate_and_listen(&relay, &eph, "m1", "ada", &req('b', 7777))
            .await
            .unwrap();
        assert_ne!(a.port, 0);
        assert!(eph.live.lock().unwrap().contains_key(&a.port));
        assert!(eph.remove_and_stop(a.port, |_| true).is_some());
        assert!(eph.live.lock().unwrap().is_empty());

        // `start_listener` must not attach a listener for a removed allocation.
        start_listener(&relay, &eph, &a).await;
        assert!(eph.live.lock().unwrap().is_empty());
    }

    #[test]
    fn a_lease_never_outlives_the_end_and_renews_for_its_machine_only() {
        let t = shares(TcpShareConfig::default());
        let mut r = req('a', 25565);
        r.ttl_secs = Some(120);
        let a = t.allocate("m1", "ada", &r).unwrap();
        assert!(a.lease_until <= a.ends);
        assert!(t.keepalive("other", a.port).is_none());
        let b = t.keepalive("m1", a.port).unwrap();
        assert!(b.lease_until <= b.ends);
    }

    #[test]
    fn allocations_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("relay.tcp.json");
        let t = TcpShares::open(TcpShareConfig::default(), Some(file.clone())).unwrap();
        let a = t.allocate("m1", "ada", &req('a', 25565)).unwrap();
        assert!(t.flush_blocking(Duration::from_secs(10)));
        let again = TcpShares::open(TcpShareConfig::default(), Some(file)).unwrap();
        assert_eq!(again.list(), vec![a]);
    }

    #[test]
    fn per_address_connection_rate() {
        let t = shares(TcpShareConfig {
            conn_rps_per_ip: 0.001,
            conn_burst_per_ip: 3.0,
            ..TcpShareConfig::default()
        });
        let ip = IpAddr::from([203, 0, 113, 7]);
        assert!(t.admit_ip(ip) && t.admit_ip(ip) && t.admit_ip(ip));
        assert!(!t.admit_ip(ip));
        assert!(t.admit_ip(IpAddr::from([203, 0, 113, 8])));
    }

    #[tokio::test]
    async fn the_byte_budget_holds_a_share_to_its_rate() {
        // 64 KiB/s with one second of burst.
        let b = ByteBucket::new(64 * 1024);
        let start = Instant::now();
        // The burst passes at once.
        b.take(32 * 1024).await;
        b.take(32 * 1024).await;
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "{:?}",
            start.elapsed()
        );
        // Then 128 KiB more takes about two seconds.
        for _ in 0..4 {
            b.take(32 * 1024).await;
        }
        let all = start.elapsed();
        assert!(all >= Duration::from_millis(1500), "{all:?}");
        assert!(all < Duration::from_secs(6), "{all:?}");
        // A single write larger than the whole budget still passes (it waits
        // for a full bucket, never forever).
        tokio::time::timeout(Duration::from_secs(5), b.take(256 * 1024))
            .await
            .expect("an oversized write is not stuck");
    }

    #[test]
    fn the_connection_count_drops_when_a_connection_ends() {
        let n = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let guards: Vec<ConnGuard> = (0..64).map(|_| ConnGuard::take(&n, 64).unwrap()).collect();
        assert_eq!(n.load(std::sync::atomic::Ordering::SeqCst), 64);
        assert!(ConnGuard::take(&n, 64).is_none(), "over the cap");
        drop(guards);
        assert_eq!(n.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn proxy_v2_header_gives_the_client_address() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
            let mut h = vec![
                0x0D, 0x0A, 0x0D, 0x0A, 0x00, 0x0D, 0x0A, 0x51, 0x55, 0x49, 0x54, 0x0A, 0x21, 0x11,
                0x00, 0x0C,
            ];
            h.extend_from_slice(&[198, 51, 100, 9, 10, 0, 0, 1, 0x30, 0x39, 0x75, 0x30]);
            s.write_all(&h).await.unwrap();
            s.write_all(b"hello").await.unwrap();
        });
        let (mut s, _) = listener.accept().await.unwrap();
        let got = read_proxy_v2(&mut s).await.unwrap().unwrap();
        assert_eq!(got, "198.51.100.9:12345".parse().unwrap());
        let mut rest = [0u8; 5];
        s.read_exact(&mut rest).await.unwrap();
        assert_eq!(&rest, b"hello");
    }

    /// A share on `127.0.0.1` with a port of its own.
    async fn listening(cfg: TcpShareConfig, r: &AllocateRequest) -> (Arc<TcpShares>, Allocation) {
        let relay = Relay::new(crate::server::RelayConfig::default());
        let tcp = Arc::new(shares(TcpShareConfig {
            ports: (0, 0),
            listen: IpAddr::from([127, 0, 0, 1]),
            public_host: "tcp.m.example".into(),
            ..cfg
        }));
        let a = allocate_and_listen(&relay, &tcp, "m1", "ada", r)
            .await
            .unwrap();
        (tcp, a)
    }

    /// Waits until the relay ended `s`, which must be well before it gives up
    /// on a handshake (5 s).
    async fn ended(s: &mut tokio::net::TcpStream, what: &str) {
        let mut b = [0u8; 1];
        let n = tokio::time::timeout(Duration::from_secs(3), s.read(&mut b))
            .await
            .unwrap_or_else(|_| panic!("{what}: still open"))
            .unwrap_or(0);
        assert_eq!(n, 0, "{what}");
    }

    fn host_checked() -> AllocateRequest {
        AllocateRequest {
            check_host: true,
            ..req('a', 25565)
        }
    }

    async fn wait_for_connections(tcp: &TcpShares, a: &Allocation, n: u32) {
        for _ in 0..500 {
            if tcp.view(a).connections == n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{} connections, not {n}", tcp.view(a).connections);
    }

    /// Clients that connect and say nothing count against the share's cap, so
    /// they cannot pile up sockets while the relay waits for a handshake.
    #[tokio::test]
    async fn connections_that_say_nothing_are_held_to_the_cap() {
        let cfg = TcpShareConfig {
            max_conns_per_share: 2,
            ..TcpShareConfig::default()
        };
        let (tcp, a) = listening(cfg, &host_checked()).await;
        let connect = || tokio::net::TcpStream::connect(("127.0.0.1", a.port));
        let _silent = (connect().await.unwrap(), connect().await.unwrap());
        wait_for_connections(&tcp, &a, 2).await;
        ended(&mut connect().await.unwrap(), "the third connection").await;
    }

    /// An IPv4 client whose address arrives as IPv4-mapped IPv6 is the one an
    /// IPv4 allowlist names.
    #[tokio::test]
    async fn an_allowlist_knows_an_ipv4_client_written_as_ipv6() {
        let cfg = TcpShareConfig {
            proxy_protocol: true,
            ..TcpShareConfig::default()
        };
        let mut r = host_checked();
        r.allow = vec!["198.51.100.0/24".into()];
        let (_tcp, a) = listening(cfg, &r).await;
        let from = |ip: &str| {
            let ip: std::net::Ipv6Addr = ip.parse().unwrap();
            let mut h = b"\r\n\r\n\0\r\nQUIT\n\x21\x21\0\x24".to_vec();
            h.extend(ip.octets());
            h.extend([0u8; 20]);
            async move {
                let mut s = tokio::net::TcpStream::connect(("127.0.0.1", a.port))
                    .await
                    .unwrap();
                s.write_all(&h).await.unwrap();
                s
            }
        };
        ended(&mut from("::ffff:203.0.113.9").await, "not on the list").await;
        // On the list: the relay goes on to wait for the handshake.
        let mut s = from("::ffff:198.51.100.9").await;
        let read = tokio::time::timeout(Duration::from_secs(1), s.read_u8()).await;
        assert!(read.is_err(), "refused: {read:?}");
    }

    #[tokio::test]
    async fn closing_a_share_ends_connections_still_being_set_up() {
        let (tcp, a) = listening(TcpShareConfig::default(), &host_checked()).await;
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", a.port))
            .await
            .unwrap();
        wait_for_connections(&tcp, &a, 1).await;
        assert!(tcp.remove_and_stop(a.port, |_| true).is_some());
        ended(&mut s, "a connection of a closed share").await;
    }

    /// The two ends of a spliced connection: the client's socket and the
    /// share's side of the WebSocket.
    async fn spliced(
        first: &[u8],
        max_bytes: u64,
        linger: Duration,
    ) -> (
        tokio::net::TcpStream,
        MachineSocket,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio_tungstenite::{tungstenite::protocol::Role, WebSocketStream};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (client, accepted) =
            tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        let ws = WebSocketStream::from_raw_socket(ours, Role::Client, None).await;
        let share = WebSocketStream::from_raw_socket(theirs, Role::Server, None).await;
        let (stream, first) = (accepted.unwrap().0, first.to_vec());
        let task = tokio::spawn(async move {
            let bytes = Arc::new(ByteBucket::new(1 << 20));
            let cut = tokio_util::sync::CancellationToken::new();
            splice(stream, ws, bytes, &cut, first, max_bytes, linger).await;
        });
        (client.unwrap(), share, task)
    }

    #[tokio::test]
    async fn a_connection_ends_when_its_share_closes_it_though_the_client_stays() {
        let (mut client, mut share, task) = spliced(b"", 0, Duration::from_millis(200)).await;
        share.send(Message::Binary(b"bye".to_vec())).await.unwrap();
        share.close(None).await.unwrap();
        let mut got = [0u8; 3];
        client.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"bye");
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the relay let go of the connection")
            .unwrap();
    }

    #[tokio::test]
    async fn a_connection_ends_when_the_client_leaves_though_its_share_does_not_answer() {
        let (client, share, task) = spliced(b"", 0, Duration::from_millis(200)).await;
        drop(client);
        // `share` never reads the close.
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the relay let go of the connection")
            .unwrap();
        drop(share);
    }

    /// The share says a last word and closes while the client keeps sending:
    /// the client reads that word and a clean end, not a reset.
    #[tokio::test]
    async fn a_client_still_sending_gets_the_shares_last_word_and_a_clean_end() {
        let (mut client, mut share, task) = spliced(b"", 0, CLOSE_LINGER).await;
        share
            .send(Message::Binary(b"kicked".to_vec()))
            .await
            .unwrap();
        share.close(None).await.unwrap();
        for _ in 0..20 {
            client.write_all(&[1u8; 1024]).await.unwrap();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let mut got = Vec::new();
        client.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"kicked");
        drop(client);
        task.await.unwrap();
    }

    /// A client that closes its half still gets what the share had sent.
    #[tokio::test]
    async fn what_the_share_sent_still_arrives_after_the_client_stops_sending() {
        let (mut client, mut share, task) = spliced(b"", 0, CLOSE_LINGER).await;
        client.write_all(b"last").await.unwrap();
        client.shutdown().await.unwrap();
        assert_eq!(
            share.next().await.unwrap().unwrap(),
            Message::Binary(b"last".to_vec())
        );
        share
            .send(Message::Binary(b"reply".to_vec()))
            .await
            .unwrap();
        let mut got = [0u8; 5];
        client.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"reply");
        drop(share);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn bytes_read_for_the_handshake_count_against_the_data_cap() {
        let (_client, mut share, task) = spliced(&[7u8; 100], 64, CLOSE_LINGER).await;
        let got = tokio::time::timeout(Duration::from_secs(5), share.next())
            .await
            .expect("the connection ended");
        assert!(!matches!(got, Some(Ok(Message::Binary(_)))), "{got:?}");
        task.await.unwrap();
    }

    #[test]
    fn connections_moving_at_once_never_pass_the_data_cap_together() {
        const CAP: u64 = 1_000_000;
        let b = ByteBucket::new(1 << 20);
        let start = std::sync::Barrier::new(8);
        let carried: u64 = std::thread::scope(|s| {
            let threads: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        start.wait();
                        (0..50_000).filter(|_| b.reserve(7, CAP)).count() as u64 * 7
                    })
                })
                .collect();
            threads.into_iter().map(|t| t.join().unwrap()).sum()
        });
        assert!(carried <= CAP && carried > CAP - 7, "{carried}");
        assert_eq!(b.moved(), CAP, "the share counts as full");
    }

    /// A computer that never answers, and a relay that still holds its own end
    /// of the in-process connection: only the token says that it is over.
    #[tokio::test]
    async fn ending_the_connection_ends_its_request_to_the_computer() {
        const ID: &str = "machine-0001";
        let relay = Relay::new(crate::server::RelayConfig {
            tokens: vec!["static-token".into()],
            tcp_shares: Some(TcpShareConfig {
                listen: IpAddr::from([127, 0, 0, 1]),
                edge: true,
                ..TcpShareConfig::default()
            }),
            ..crate::server::RelayConfig::default()
        });
        let listen = || tokio::net::TcpListener::bind("127.0.0.1:0");
        let (listener, silent) = (listen().await.unwrap(), listen().await.unwrap());
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let serving = relay.clone();
        tokio::spawn(async move {
            let _ = serving.serve(listener, std::future::pending()).await;
        });
        let stop = tokio_util::sync::CancellationToken::new();
        let _stops = stop.clone().drop_guard();
        let local = silent.local_addr().unwrap();
        let join = crate::client::JoinConfig::new(url, "static-token".into(), ID.into(), local);
        tokio::spawn(crate::client::run(join, stop));
        let eventually = async |what: &str, ok: &dyn Fn() -> bool| {
            for _ in 0..1000 {
                if ok() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("never: {what}");
        };
        eventually("the computer is in", &|| relay.machine(ID).is_some()).await;

        let share = Allocation {
            port: 1,
            machine: ID.into(),
            owner: String::new(),
            token: "a".repeat(40),
            target_port: 25565,
            service: None,
            srv_name: None,
            name: None,
            created: 0,
            lease_until: u64::MAX,
            ends: u64::MAX,
            allow: Vec::new(),
            check_host: false,
            max_bytes: 0,
        };
        let connection = tokio_util::sync::CancellationToken::new();
        let client = "127.0.0.1:1".parse().unwrap();
        let token = ClientConnection(connection.clone());
        let mut socket = Box::pin(open_machine_socket(&relay, &share, client, token));
        let open = || relay.streams.open() == 1;
        tokio::select! {
            answer = &mut socket => panic!("nobody answers: {:?}", answer.err()),
            () = eventually("the request is open", &open) => {}
        }
        connection.cancel();
        eventually("its place is given back", &|| relay.streams.open() == 0).await;
    }

    /// The sweep and an owner's close act on what they looked up. By then the
    /// port may have been closed and given to another account's share.
    #[test]
    fn closing_a_share_never_closes_the_one_that_got_its_port_since() {
        let t = shares(TcpShareConfig {
            ports: (26000, 26000),
            ..TcpShareConfig::default()
        });
        let ada = t.allocate("m1", "ada", &req('a', 7777)).unwrap();
        assert!(t.remove_and_stop(ada.port, |cur| *cur == ada).is_some());
        let bob = t.allocate("m2", "bob", &req('b', 7777)).unwrap();
        assert_eq!(bob.port, ada.port);
        assert!(t.remove_and_stop(ada.port, |cur| *cur == ada).is_none());
        assert!(t
            .remove_and_stop(ada.port, |cur| cur.machine == "m1")
            .is_none());
        assert_eq!(t.list(), vec![bob]);
    }

    #[test]
    fn an_ipv6_client_cannot_leave_its_connection_rate_by_changing_address() {
        let t = shares(TcpShareConfig {
            conn_rps_per_ip: 0.001,
            conn_burst_per_ip: 3.0,
            ..TcpShareConfig::default()
        });
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let admitted = (0..50)
            .filter(|i| t.admit_ip(ip(&format!("2001:db8:1:2::{i:x}"))))
            .count();
        assert_eq!(admitted, 3);
        assert!(t.admit_ip(ip("2001:db8:1:3::1")), "another network");
        assert_eq!(client_network(ip("::ffff:192.0.2.1")), ip("192.0.2.1"));
    }

    #[test]
    fn a_flood_of_addresses_keeps_the_connection_rates_bounded() {
        let t = shares(TcpShareConfig::default());
        for i in 0..crate::viewer::MAX_RECENT as u32 * 3 {
            assert!(t.admit_ip(IpAddr::from((0x0a00_0000 + i).to_be_bytes())));
        }
        let held = t.per_ip.lock().unwrap().len();
        assert!(held <= crate::viewer::MAX_RECENT, "{held}");
    }

    #[test]
    fn service_names_are_ones_dns_takes() {
        for ok in ["minecraft", "a", "7days", "x-1-y"] {
            assert!(valid_service(ok), "{ok}");
        }
        for bad in [
            "",
            "-a",
            "a-",
            "a--b",
            "123",
            "1-2",
            "a_b",
            "abcdefghijklmnop",
        ] {
            assert!(!valid_service(bad), "{bad}");
        }
    }

    /// A Cloudflare stand-in: SRV records by id. Names with `refused` cannot be
    /// created, the record `stuck` cannot be deleted.
    #[derive(Default)]
    struct FakeDns {
        records: Mutex<BTreeMap<String, serde_json::Value>>,
        lists: AtomicU32,
        running: AtomicU32,
        overlapped: AtomicBool,
    }

    async fn fake_dns() -> (Arc<FakeDns>, DnsConfig) {
        use serde_json::{json, Value};
        type Dns = State<Arc<FakeDns>>;
        async fn list(State(dns): Dns) -> Json<Value> {
            if dns.running.fetch_add(1, Ordering::SeqCst) > 0 {
                dns.overlapped.store(true, Ordering::SeqCst);
            }
            dns.lists.fetch_add(1, Ordering::SeqCst);
            let records: Vec<_> = dns.records.lock().unwrap().values().cloned().collect();
            tokio::time::sleep(Duration::from_millis(50)).await;
            dns.running.fetch_sub(1, Ordering::SeqCst);
            Json(json!({"success": true, "result": records}))
        }
        async fn create(State(dns): Dns, Json(mut r): Json<Value>) -> Response {
            if r["name"].as_str().unwrap().contains("refused") {
                let body = json!({"success": false, "errors": ["invalid name"]});
                return (StatusCode::BAD_REQUEST, Json(body)).into_response();
            }
            let id = uuid::Uuid::new_v4().simple().to_string();
            r["id"] = json!(id);
            dns.records.lock().unwrap().insert(id, r);
            Json(json!({"success": true})).into_response()
        }
        async fn remove(State(dns): Dns, Path((_, id)): Path<(String, String)>) -> Response {
            if id == "stuck" {
                let body = json!({"success": false, "errors": ["try later"]});
                return (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response();
            }
            dns.records.lock().unwrap().remove(&id);
            Json(json!({"success": true})).into_response()
        }
        let dns = Arc::new(FakeDns::default());
        let app = Router::new()
            .route("/zones/{zone}/dns_records", get(list).post(create))
            .route("/zones/{zone}/dns_records/{id}", delete(remove))
            .with_state(dns.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = DnsConfig {
            zone_id: "zone".into(),
            token: "token".into(),
            api_base: format!("http://{}", listener.local_addr().unwrap()),
        };
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (dns, config)
    }

    fn with_dns(dns: DnsConfig) -> Arc<TcpShares> {
        Arc::new(shares(TcpShareConfig {
            public_host: "tcp.m.example".into(),
            srv_domain: Some("m.example".into()),
            dns: Some(dns),
            per_account: 100,
            per_machine: 100,
            ..TcpShareConfig::default()
        }))
    }

    /// One account's record that DNS refuses, or a stale one that cannot be
    /// deleted, does not keep the other shares from getting their names.
    #[tokio::test]
    async fn one_refused_dns_record_does_not_hold_up_the_others() {
        let (dns, config) = fake_dns().await;
        let t = with_dns(config);
        let record = |id: &str, comment: &str| {
            let r =
                serde_json::json!({"id": id, "name": format!("_x._tcp.{id}"), "comment": comment});
            dns.records.lock().unwrap().insert(id.into(), r);
        };
        record("stuck", "cua-relay tcp-share m.example 26001");
        record("stale", "cua-relay tcp-share m.example 26002");
        // Another relay's, whose domain begins like this one's.
        record("other", "cua-relay tcp-share m.example.net 26003");
        for (i, c) in ('a'..='f').enumerate() {
            let a = t.allocate("m1", "ada", &req(c, 7777)).unwrap();
            if i % 2 == 0 {
                let mut g = t.allocations.lock().unwrap();
                g.get_mut(&a.port).unwrap().srv_name = Some(format!("refused-{i}.m.example"));
            }
        }
        let error = reconcile_dns(&t).await.unwrap_err();
        assert_eq!(error.matches("create ").count(), 3, "{error}");
        assert!(error.contains("delete _x._tcp.stuck: HTTP 500"), "{error}");
        let g = dns.records.lock().unwrap();
        assert!(g.contains_key("other"), "another relay's record");
        assert!(!g.contains_key("stale"));
        // `stuck`, `other` and the three shares with a good name.
        assert_eq!(g.len(), 5, "{g:?}");
    }

    #[tokio::test]
    async fn dns_passes_run_one_at_a_time_and_do_not_pile_up() {
        let (dns, config) = fake_dns().await;
        let t = with_dns(config);
        let mut ports = Vec::new();
        for c in "abcdef0123456789".chars() {
            ports.push(t.allocate("m1", "ada", &req(c, 7777)).unwrap().port);
            request_dns_pass(&t);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // The last pass sees the last change.
        for _ in 0..500 {
            if dns.records.lock().unwrap().len() >= ports.len() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let _idle = t.dns_pass.lock().await;
        assert_eq!(dns.records.lock().unwrap().len(), ports.len(), "no doubles");
        assert!(!dns.overlapped.load(Ordering::SeqCst));
        let lists = dns.lists.load(Ordering::SeqCst);
        assert!(lists < ports.len() as u32, "{lists} passes");
    }
}
