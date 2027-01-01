// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! [`Mesh`]: one node on the mesh (a client device or a hosted machine).

use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, SocketAddr, SocketAddrV6};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc;

use crate::coord::{self, AuthProvider, Control, ControlConfig, ControlState, PairVerifier};
use crate::engine::{Engine, Path};
use crate::key::{NodeIdentity, PublicKey};
use crate::proto::{self, NodeKind, PeerInfo, PeerUsage};
use crate::quic::{self, MeshStream, StreamHeader};
use crate::vnet::VSocket;
use crate::{Error, Result};

/// The default mesh UDP port a machine forwards to its local QUIC media
/// port, and the one a client forward sends media datagrams to.
///
/// It is a port of the mesh's own overlay network (an in-process socket of
/// the node's own mesh address), not a port of the operating system, so two
/// nodes on one computer never compete for it. A host and the clients that
/// dial it must agree, so both take it from [`MeshConfig::media_udp_port`].
/// Every Cua build leaves it at 3212 (guest Spaces and older cua-spacesd
/// fix it there); the setting is an override for a deployment that must
/// move it.
pub const MEDIA_UDP_PORT: u16 = 3212;

/// ... and to one it lists offline (only a direct path could carry it).
const OFFLINE_CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);

/// How a node is set up.
#[derive(Clone)]
pub struct MeshConfig {
    /// The coordinator (the relay's base URL: `https://relay.example`).
    pub coordinator: String,
    /// Machine or client.
    pub kind: NodeKind,
    /// Display name.
    pub name: String,
    /// Where the node identity lives (`0600` JSON, created on first use).
    /// `None`: a fresh in-memory identity the coordinator forgets when this
    /// node disconnects (a one-off CLI run).
    pub identity_path: Option<PathBuf>,
    /// Credentials for the coordinator, fetched before every connect.
    pub auth: AuthProvider,
    /// UDP port (0: any).
    pub listen_port: u16,
    /// Static mode, machines: decides pairing requests.
    pub pair_verifier: Option<PairVerifier>,
    /// Static mode, machines: where approved client keys persist.
    pub approved_path: Option<PathBuf>,
    /// Extra STUN servers (`host:port`) besides the coordinator's.
    pub stun: Vec<String>,
    /// Never use direct paths (tests; `CUA_MESH_RELAY_ONLY=1`).
    pub relay_only: bool,
    /// Use paths on the local network (default; `CUA_MESH_LAN=0` turns it
    /// off). Off for a node whose network refuses the local network (a
    /// Space on the internet-only default): it neither pings nor
    /// advertises local addresses, so that network sees nothing of the
    /// mesh to block, and the relay and internet paths carry the traffic.
    pub lan: bool,
    /// The mesh UDP port of the peers' QUIC media service: client forwards
    /// send media datagrams to it, and a machine serves it with
    /// [`Mesh::serve_udp`] on the same number. Default
    /// [`MEDIA_UDP_PORT`].
    pub media_udp_port: u16,
    /// Divides the wait before reconnecting to the coordinator (tests
    /// only; leave at 1).
    #[doc(hidden)]
    pub reconnect_speedup: u32,
    /// How long a QUIC connection to a peer may take before the peer is
    /// unreachable (and stays so for a moment, see [`Mesh::open_stream`]).
    pub connect_timeout: Duration,
}

impl std::fmt::Debug for MeshConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MeshConfig")
            .field("coordinator", &self.coordinator)
            .field("kind", &self.kind)
            .field("name", &self.name)
            .finish()
    }
}

impl MeshConfig {
    /// Defaults for a node of `kind` at `coordinator`.
    pub fn new(
        coordinator: impl Into<String>,
        kind: NodeKind,
        identity_path: Option<PathBuf>,
        auth: AuthProvider,
    ) -> Self {
        Self {
            coordinator: coordinator.into(),
            kind,
            name: hostname(),
            identity_path,
            auth,
            listen_port: 0,
            pair_verifier: None,
            approved_path: None,
            stun: Vec::new(),
            relay_only: std::env::var("CUA_MESH_RELAY_ONLY").is_ok_and(|v| v == "1"),
            lan: !std::env::var("CUA_MESH_LAN").is_ok_and(|v| v == "0" || v == "off"),
            media_udp_port: MEDIA_UDP_PORT,
            reconnect_speedup: 1,
            connect_timeout: CONNECT_TIMEOUT,
        }
    }
}

/// How long a QUIC connection to a peer the map lists online may take
/// ([`MeshConfig::connect_timeout`]).
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// How long discovery gets to find a direct path once the relay carries no
/// traffic, before a dial gives up and connections without one are closed:
/// two rounds of pings with both sides' call-me-maybes.
const NO_PATH_WAIT: Duration = Duration::from_secs(5);

/// How long a failed dial answers for its peer: callers that waited for it,
/// and callers arriving right after, fail at once instead of each dialing
/// (and holding its local connection) for another full timeout.
/// Connections one [`Forward`] serves at once; more are closed on accept.
const MAX_FORWARD_CONNECTIONS: usize = 256;
const FAILED_DIAL_HOLD: Duration = Duration::from_secs(5);

/// The machine's hostname, for display.
pub fn hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|h| !h.is_empty())
        .or_else(|| {
            let mut cmd = std::process::Command::new("hostname");
            // A console program: no window from the app or daemon (#7641).
            #[cfg(windows)]
            std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000);
            cmd.output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        })
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "cua".into())
}

/// Static-mode client keys a machine approved (persisted).
#[derive(Debug, Default)]
pub struct Approved {
    path: Option<PathBuf>,
    keys: RwLock<Keys>,
}

#[derive(Debug, Default)]
struct Keys {
    set: BTreeSet<PublicKey>,
    /// The file does not hold `set` (a save failed): the next change, or the
    /// same one again, saves it.
    unsaved: bool,
}

impl Approved {
    /// Loads from `path` (missing: empty). A file that is there but cannot be
    /// read is an error: starting empty would overwrite it on the next
    /// approval.
    pub fn load(path: Option<PathBuf>) -> Result<Self> {
        let set = match &path {
            None => BTreeSet::new(),
            Some(p) => match std::fs::read_to_string(p) {
                Ok(raw) => serde_json::from_str(&raw)
                    .map_err(|e| Error::Io(format!("{}: {e}", p.display())))?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeSet::new(),
                Err(e) => return Err(Error::Io(format!("{}: {e}", p.display()))),
            },
        };
        Ok(Self {
            path,
            keys: RwLock::new(Keys {
                set,
                unsaved: false,
            }),
        })
    }

    /// Approved?
    pub fn contains(&self, k: &PublicKey) -> bool {
        self.keys.read().expect("keys").set.contains(k)
    }

    /// Approves `k` and saves. On an error `k` is approved until this node
    /// stops.
    pub fn add(&self, k: PublicKey) -> Result<()> {
        self.change(|set| set.insert(k)).map(|_| ())
    }

    /// Revokes `k` and saves; returns whether it was approved. On an error
    /// `k` is revoked until this node stops; call again to save.
    pub fn remove(&self, k: &PublicKey) -> Result<bool> {
        self.change(|set| set.remove(k))
    }

    /// Applies `f` (which returns whether it changed the set) and saves under
    /// the same lock, so an older set never overwrites a newer one.
    fn change(&self, f: impl FnOnce(&mut BTreeSet<PublicKey>) -> bool) -> Result<bool> {
        let mut keys = self.keys.write().expect("keys");
        let changed = f(&mut keys.set);
        keys.unsaved |= changed;
        if keys.unsaved {
            if let Some(path) = &self.path {
                let json =
                    serde_json::to_vec_pretty(&keys.set).map_err(|e| Error::Io(e.to_string()))?;
                crate::key::write_private(path, &json)
                    .map_err(|e| Error::Io(format!("{}: {e}", path.display())))?;
            }
            keys.unsaved = false;
        }
        Ok(changed)
    }
}

/// A stream a peer opened to this node.
pub struct IncomingStream {
    /// Who.
    pub peer: PeerInfo,
    /// What it asked for.
    pub header: StreamHeader,
    /// The stream.
    pub stream: MeshStream,
}

impl std::fmt::Debug for IncomingStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IncomingStream")
            .field("peer", &self.peer.node_key)
            .field("service", &self.header.service)
            .finish()
    }
}

/// A peer, for status displays and measurements.
#[derive(Debug, Clone, Serialize)]
pub struct PeerStatus {
    /// Node key.
    pub node_key: PublicKey,
    /// Name.
    pub name: String,
    /// Machine id (machines).
    pub machine_id: Option<String>,
    /// Kind.
    pub kind: NodeKind,
    /// Online at the coordinator.
    pub online: bool,
    /// `direct <addr>` or `relay`.
    pub path: String,
    /// Direct path round trip, when direct.
    pub rtt_ms: Option<f64>,
    /// Seconds since the last WireGuard handshake.
    pub handshake_age_s: Option<f64>,
    /// Encrypted bytes sent and received, direct and relayed.
    pub tx_direct: u64,
    /// See `tx_direct`.
    pub tx_relay: u64,
    /// See `tx_direct`.
    pub rx_direct: u64,
    /// See `tx_direct`.
    pub rx_relay: u64,
    /// Path switches so far.
    pub path_switches: u64,
    /// `lan`, `direct` or `relay`.
    pub path_kind: String,
    /// Why this path, in plain words ("Fastest path: the local network,
    /// 2 ms").
    pub why: String,
}

/// Why traffic to a peer takes `path`, in plain words, and its kind.
pub fn path_why(
    path: &crate::engine::Path,
    rtt_ms: Option<f64>,
    prefer: crate::engine::Prefer,
    relay_only: bool,
) -> (String, String) {
    use crate::engine::{Path, Prefer, is_lan};
    let ms = rtt_ms.map(|m| format!(", {m:.0} ms")).unwrap_or_default();
    match path {
        Path::Relay if prefer == Prefer::Relay || relay_only => (
            "relay".into(),
            "Pinned to the relay (end-to-end encrypted)".into(),
        ),
        Path::Relay => (
            "relay".into(),
            "No direct path answered yet; the relay carries it (end-to-end encrypted)".into(),
        ),
        Path::Direct(a) if is_lan(a) => (
            "lan".into(),
            if prefer == Prefer::Lan {
                format!("Pinned to the local network{ms}")
            } else {
                format!("Fastest path: the local network{ms}")
            },
        ),
        Path::Direct(_) => (
            "direct".into(),
            if prefer == Prefer::Lan {
                format!("No local network path answered; direct across the internet{ms}")
            } else {
                format!("Fastest path: direct across the internet{ms}")
            },
        ),
    }
}

/// The node's status.
#[derive(Debug, Clone, Serialize)]
pub struct Status {
    /// Mesh address.
    pub addr: std::net::Ipv6Addr,
    /// Node key.
    pub node_key: PublicKey,
    /// Coordinator connection.
    pub connected: bool,
    /// Account or static.
    pub mode: Option<proto::Mode>,
    /// Our candidate endpoints.
    pub endpoints: Vec<SocketAddr>,
    /// Peers.
    pub peers: Vec<PeerStatus>,
    /// Last coordinator error.
    pub last_error: Option<String>,
    /// Why the relay carries no traffic ([`Mesh::relay_unavailable`]).
    pub relay_unavailable: Option<String>,
    /// The path pin (`auto` unless set).
    pub prefer: crate::engine::Prefer,
}

struct Inner {
    identity: NodeIdentity,
    engine: Arc<Engine>,
    control: Arc<Control>,
    endpoint: quinn::Endpoint,
    conns: tokio::sync::Mutex<HashMap<PublicKey, quinn::Connection>>,
    /// One connect at a time per peer (callers to the same peer share it);
    /// peers never wait on each other's connects.
    connecting: std::sync::Mutex<HashMap<PublicKey, Arc<tokio::sync::Mutex<()>>>>,
    incoming: tokio::sync::Mutex<mpsc::Receiver<IncomingStream>>,
    stun: Vec<String>,
    shutdown: coord::tokio_util_cancel::Token,
    approved: Option<Arc<Approved>>,
    /// [`MeshConfig::media_udp_port`].
    media_udp_port: u16,
    udp_services: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// The peer flows of every [`Mesh::serve_udp`] service.
    udp_flows: Mutex<Vec<UdpFlows>>,
    endpoints: Mutex<Vec<SocketAddr>>,
    /// Connections peers opened to us, oldest first, so a peer that leaves
    /// the map or whose access changes is cut.
    inbound: Mutex<Vec<Inbound>>,
    connect_timeout: Duration,
    /// The last failed dial per peer: when, whether the map listed the
    /// peer online then, and why.
    failed_dials: Mutex<HashMap<PublicKey, (Instant, bool, String)>>,
}

/// Connections one peer may hold open to this node. A client uses one; the
/// rest are ones it lost and that did not time out yet. Each may buffer up to
/// its receive window here.
const MAX_PEER_CONNECTIONS: usize = 16;

/// A connection a peer opened to this node.
struct Inbound {
    peer: PublicKey,
    access: Access,
    conn: quinn::Connection,
}

/// What a peer may do here: the user, account and role of its grant (its
/// display name and email may change without a reconnect).
type Access = Option<(String, String, String)>;

fn access_of(info: &PeerInfo) -> Access {
    info.grant
        .as_ref()
        .map(|g| (g.user.clone(), g.account.clone(), g.role.clone()))
}

/// One node on the mesh. Cheap to clone.
#[derive(Clone)]
pub struct Mesh {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Mesh {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mesh")
            .field("addr", &self.inner.identity.addr())
            .finish()
    }
}

impl Mesh {
    /// Starts the node: binds its UDP sockets, connects to the coordinator
    /// in the background and serves its stream endpoint. Use
    /// [`Mesh::wait_ready`] to wait for the first network map.
    pub async fn start(cfg: MeshConfig) -> Result<Self> {
        let identity = match &cfg.identity_path {
            Some(path) => NodeIdentity::load_or_create(path)?,
            None => NodeIdentity::generate()?,
        };
        let engine = Engine::new(identity.clone(), cfg.listen_port, cfg.relay_only)
            .await
            .map_err(|e| Error::Io(format!("udp: {e}")))?;
        engine.set_lan_allowed(cfg.lan);
        let prefer = crate::engine::Prefer::from_env();
        if prefer != crate::engine::Prefer::Auto {
            engine.set_prefer(prefer);
        }
        let control = Control::new();
        let approved = match cfg.kind {
            NodeKind::Machine => Some(Arc::new(Approved::load(cfg.approved_path.clone())?)),
            NodeKind::Client => None,
        };
        let sock = engine
            .vnet
            .bind(quic::STREAM_PORT)
            .map_err(|e| Error::Io(e.to_string()))?;
        let endpoint = quic::endpoint(&identity, sock)?;
        let (in_tx, in_rx) = mpsc::channel(256);
        let shutdown = coord::tokio_util_cancel::Token::new();
        let inner = Arc::new(Inner {
            identity: identity.clone(),
            engine: engine.clone(),
            control: control.clone(),
            endpoint: endpoint.clone(),
            conns: tokio::sync::Mutex::new(HashMap::new()),
            connecting: std::sync::Mutex::new(HashMap::new()),
            incoming: tokio::sync::Mutex::new(in_rx),
            stun: cfg.stun.clone(),
            shutdown: shutdown.clone(),
            approved: approved.clone(),
            media_udp_port: cfg.media_udp_port,
            udp_services: Mutex::new(Vec::new()),
            udp_flows: Mutex::new(Vec::new()),
            endpoints: Mutex::new(Vec::new()),
            inbound: Mutex::new(Vec::new()),
            connect_timeout: cfg.connect_timeout,
            failed_dials: Mutex::new(HashMap::new()),
        });
        // Coordinator connection.
        tokio::spawn(coord::run(
            ControlConfig {
                url: cfg.coordinator.clone(),
                kind: cfg.kind,
                name: cfg.name.clone(),
                auth: cfg.auth.clone(),
                pair_verifier: cfg.pair_verifier.clone(),
                approved,
                ephemeral: cfg.identity_path.is_none(),
                reconnect_speedup: cfg.reconnect_speedup.max(1),
                write_timeout: coord::WRITE_TIMEOUT,
                identity_path: cfg.identity_path.clone(),
            },
            control,
            engine.clone(),
            identity,
            shutdown.clone(),
        ));
        // Incoming streams (machines serve; a client refuses any
        // connection a peer opens to it).
        tokio::spawn(accept_loop(
            Arc::downgrade(&inner),
            endpoint,
            in_tx,
            cfg.kind == NodeKind::Machine,
        ));
        // Endpoint discovery.
        tokio::spawn(discovery_loop(Arc::downgrade(&inner)));
        // A refused device loses every connection at once.
        tokio::spawn(denial_loop(
            Arc::downgrade(&inner),
            inner.control.state.subscribe(),
        ));
        // Connections only a relay that stopped could carry end.
        tokio::spawn(stranded_loop(
            Arc::downgrade(&inner),
            inner.control.state.subscribe(),
        ));
        // Peers that leave the map lose their connections.
        tokio::spawn(prune_loop(Arc::downgrade(&inner), engine.subscribe_peers()));
        Ok(Self { inner })
    }

    /// Waits until the coordinator welcomed this node and sent a map.
    pub async fn wait_ready(&self, timeout: Duration) -> Result<()> {
        let mut rx = self.inner.control.state.subscribe();
        // Ready, or a coordinator that says it has no mesh (or speaks an
        // unsupported version) or refuses this node (a revoked device): no
        // point waiting for either to change.
        let ready = rx.wait_for(|s| {
            (s.connected && s.has_netmap)
                || s.denied.is_some()
                || s.unsupported
                || s.last_error
                    .as_deref()
                    .is_some_and(|e| e.contains("no mesh coordinator"))
        });
        match tokio::time::timeout(timeout, ready).await {
            Ok(Ok(s)) if s.connected && s.has_netmap => Ok(()),
            _ => {
                let s = self.inner.control.state.borrow().clone();
                if s.connected && s.has_netmap {
                    return Ok(());
                }
                if let Some(reason) = s.denied {
                    return Err(Error::Refused(reason));
                }
                if s.unsupported {
                    return Err(Error::Unsupported(
                        s.last_error
                            .unwrap_or_else(|| "the relay has no mesh coordinator".into()),
                    ));
                }
                Err(match s.last_error {
                    Some(e) if e.contains("no mesh coordinator") => Error::Unsupported(e),
                    Some(e) => Error::Unreachable(e),
                    None if s.connected => Error::Unreachable(
                        "the mesh coordinator did not answer (connected, waiting for the initial network map)"
                            .into(),
                    ),
                    None => Error::Unreachable("the mesh coordinator did not answer".into()),
                })
            }
        }
    }

    /// The coordinator connection's state.
    pub fn control_state(&self) -> ControlState {
        self.inner.control.state.borrow().clone()
    }

    /// This node's key.
    pub fn node_key(&self) -> PublicKey {
        self.inner.identity.public()
    }

    /// This node's mesh address.
    pub fn addr(&self) -> std::net::Ipv6Addr {
        self.inner.identity.addr()
    }

    /// The mesh UDP port client forwards of this node send media datagrams
    /// to ([`MeshConfig::media_udp_port`]).
    pub fn media_udp_port(&self) -> u16 {
        self.inner.media_udp_port
    }

    /// Current peers.
    pub fn peers(&self) -> Vec<PeerInfo> {
        self.inner
            .engine
            .peers()
            .iter()
            .map(|p| p.info.read().expect("info").clone())
            .collect()
    }

    /// The peer serving machine `machine_id`, if it is in the map.
    pub fn machine(&self, machine_id: &str) -> Option<PeerInfo> {
        self.peers()
            .into_iter()
            .find(|p| p.kind == NodeKind::Machine && p.machine_id.as_deref() == Some(machine_id))
    }

    /// Bumped on every network map (a peer joined, left, or went online or
    /// offline): a caller that shows peers' state reads it again.
    pub fn subscribe_peers(&self) -> tokio::sync::watch::Receiver<u64> {
        self.inner.engine.subscribe_peers()
    }

    /// Waits up to `timeout` for machine `machine_id` to be in the map.
    pub async fn wait_machine(&self, machine_id: &str, timeout: Duration) -> Option<PeerInfo> {
        let mut rx = self.inner.engine.subscribe_peers();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(p) = self.machine(machine_id) {
                return Some(p);
            }
            if tokio::time::timeout_at(deadline, rx.changed())
                .await
                .is_err()
            {
                return None;
            }
        }
    }

    /// [`Self::wait_machine`], but answers as soon as the coordinator's
    /// network map has arrived: a machine missing from it is not on the
    /// mesh (an older cua-spacesd, or a machine with the mesh off), so a
    /// caller that can fall back does not wait out `timeout` for it.
    pub async fn wait_machine_in_map(
        &self,
        machine_id: &str,
        timeout: Duration,
    ) -> Option<PeerInfo> {
        let mut peers = self.inner.engine.subscribe_peers();
        let mut control = self.inner.control.state.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(p) = self.machine(machine_id) {
                return Some(p);
            }
            if control.borrow_and_update().has_netmap {
                return None;
            }
            let changed = async {
                tokio::select! {
                    r = peers.changed() => r.is_ok(),
                    r = control.changed() => r.is_ok(),
                }
            };
            match tokio::time::timeout_at(deadline, changed).await {
                Ok(true) => {}
                _ => return self.machine(machine_id),
            }
        }
    }

    /// The path traffic to `peer` takes right now.
    pub fn path(&self, peer: &PublicKey) -> Option<Path> {
        self.inner.engine.peer(peer).map(|p| p.path())
    }

    /// The round trip of the path to `peer` when it is direct (the last
    /// disco pong), else `None`.
    pub fn rtt(&self, peer: &PublicKey) -> Option<Duration> {
        self.inner
            .engine
            .peer(peer)
            .filter(|p| matches!(p.path(), Path::Direct(_)))
            .and_then(|p| p.rtt())
    }

    /// Starts looking for a direct path to `peer` now (before any traffic)
    /// and waits up to `within` for one: the path then (`None` when the
    /// peer is not in the map).
    pub async fn warm(&self, peer: &PublicKey, within: Duration) -> Option<Path> {
        self.inner.engine.want(peer);
        let deadline = tokio::time::Instant::now() + within;
        loop {
            let path = self.path(peer)?;
            if matches!(path, Path::Direct(_)) || tokio::time::Instant::now() >= deadline {
                return Some(path);
            }
            self.inner.engine.want(peer);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Status for displays and measurements.
    pub fn status(&self) -> Status {
        let state = self.inner.control.state.borrow().clone();
        let prefer = self.inner.engine.prefer();
        let relay_only = self.inner.engine.relay_only();
        let relay_unavailable = self.relay_unavailable();
        let peers = self
            .inner
            .engine
            .peers()
            .iter()
            .map(|p| {
                let info = p.info.read().expect("info").clone();
                use std::sync::atomic::Ordering::Relaxed;
                let path = p.path();
                let rtt_ms = p.rtt().map(|d| d.as_secs_f64() * 1000.0);
                let (path_kind, why) = match &relay_unavailable {
                    Some(why) if path == Path::Relay => ("relay".into(), why.clone()),
                    _ => path_why(&path, rtt_ms, prefer, relay_only),
                };
                PeerStatus {
                    node_key: info.node_key,
                    name: info.name.clone(),
                    machine_id: info.machine_id.clone(),
                    kind: info.kind,
                    online: info.online,
                    path: path.to_string(),
                    rtt_ms,
                    handshake_age_s: p.handshake_age().map(|d| d.as_secs_f64()),
                    tx_direct: p.counters.tx_direct.load(Relaxed),
                    tx_relay: p.counters.tx_relay.load(Relaxed),
                    rx_direct: p.counters.rx_direct.load(Relaxed),
                    rx_relay: p.counters.rx_relay.load(Relaxed),
                    path_switches: p.path_switches(),
                    path_kind,
                    why,
                }
            })
            .collect();
        Status {
            addr: self.addr(),
            node_key: self.node_key(),
            connected: state.connected,
            mode: state.mode,
            endpoints: self.inner.control_endpoints(),
            peers,
            last_error: state.last_error,
            relay_unavailable,
            prefer,
        }
    }

    async fn connection(&self, peer: &PeerInfo) -> Result<quinn::Connection> {
        if let Some(c) = self.live_connection(&peer.node_key).await {
            return Ok(c);
        }
        // Per peer: a peer that does not answer holds up only its own
        // callers, never connections to the others (an offline computer
        // used to stall every other one for the whole connect timeout), and
        // none dials while holding the connection map (a daemon probing an
        // offline machine every few seconds piled up thousands of accepted
        // loopback connections that way).
        let gate = self
            .inner
            .connecting
            .lock()
            .expect("connecting")
            .entry(peer.node_key)
            .or_default()
            .clone();
        let _turn = gate.lock().await;
        if let Some(c) = self.live_connection(&peer.node_key).await {
            return Ok(c);
        }
        // A dial that just failed answers the callers that waited for it.
        if let Some(why) = self.recent_failure(peer) {
            return Err(Error::Unreachable(why));
        }
        self.inner.engine.want(&peer.node_key);
        // A peer the map lists offline gets a short try (a direct path may
        // still carry it), not the full wait.
        let within = if peer.online {
            self.inner.connect_timeout
        } else {
            OFFLINE_CONNECT_TIMEOUT.min(self.inner.connect_timeout)
        };
        let mut timed_out = false;
        let dial = quic::connect(&self.inner.endpoint, peer.addr(), &peer.quic_pin);
        let dialed = tokio::time::timeout(within, async {
            tokio::select! {
                dialed = dial => dialed,
                why = self.until_no_path(&peer.node_key) => Err(Error::Unreachable(why)),
            }
        })
        .await
        .unwrap_or_else(|_| {
            timed_out = true;
            Err(Error::Unreachable(if peer.online {
                format!("{} did not answer on the mesh", peer.name)
            } else {
                format!("{} is offline", peer.name)
            }))
        });
        match dialed {
            Ok(c) => {
                // Refused, or the peer left the map, while connecting: as if
                // the connection had been open then (`denial_loop`,
                // `prune_loop`).
                if let Some(reason) = self.denied() {
                    c.close(3u32.into(), b"device refused");
                    return Err(Error::Refused(reason));
                }
                if self.inner.engine.peer(&peer.node_key).is_none() {
                    c.close(2u32.into(), b"peer removed");
                    return Err(Error::NotFound(format!("{} left the mesh", peer.name)));
                }
                self.inner
                    .conns
                    .lock()
                    .await
                    .insert(peer.node_key, c.clone());
                self.inner
                    .failed_dials
                    .lock()
                    .expect("failed dials")
                    .remove(&peer.node_key);
                Ok(c)
            }
            Err(e) => {
                // Only a dial that held its connection for the whole timeout
                // is remembered: one that failed at once (the peer not yet
                // listening) costs nothing to retry, and holding it made the
                // next caller fail for no reason.
                if timed_out {
                    self.inner
                        .failed_dials
                        .lock()
                        .expect("failed dials")
                        .insert(peer.node_key, (Instant::now(), peer.online, e.to_string()));
                }
                Err(e)
            }
        }
    }

    async fn live_connection(&self, peer: &PublicKey) -> Option<quinn::Connection> {
        self.inner
            .conns
            .lock()
            .await
            .get(peer)
            .filter(|c| c.close_reason().is_none())
            .cloned()
    }

    /// Why the last dial to `peer` failed, when it failed less than
    /// [`FAILED_DIAL_HOLD`] ago and the map still lists it as it did then
    /// (a peer that came online since gets a fresh dial).
    fn recent_failure(&self, peer: &PeerInfo) -> Option<String> {
        let failed = self.inner.failed_dials.lock().expect("failed dials");
        failed
            .get(&peer.node_key)
            .filter(|(at, online, _)| at.elapsed() < FAILED_DIAL_HOLD && *online == peer.online)
            .map(|(_, _, why)| why.clone())
    }

    /// Why this node can no longer use the mesh, while it holds: its
    /// device was refused, or the relay turned its mesh off. Callers with
    /// a fallback (the relay's HTTPS path) switch to it.
    pub fn unusable(&self) -> Option<String> {
        let s = self.inner.control.state.borrow();
        if s.connected {
            return None;
        }
        s.denied.clone().or_else(|| {
            s.unsupported.then(|| {
                s.last_error
                    .clone()
                    .unwrap_or_else(|| "the relay has no mesh coordinator".into())
            })
        })
    }

    /// Why the relay carries no traffic, while it says so (its monthly limit
    /// is reached). Peers with a direct path are reached all the same.
    pub fn relay_unavailable(&self) -> Option<String> {
        if !self.inner.engine.relay_held() {
            return None;
        }
        self.inner.control.state.borrow().relay_unavailable.clone()
    }

    /// Resolves, with the reason, once the relay has carried no traffic for
    /// [`NO_PATH_WAIT`] and no direct path to `peer` was found meanwhile.
    async fn until_no_path(&self, peer: &PublicKey) -> String {
        let mut since = None;
        loop {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let direct = matches!(self.path(peer), Some(Path::Direct(_)));
            match self.relay_unavailable().filter(|_| !direct) {
                None => since = None,
                Some(why) => {
                    if since.get_or_insert_with(Instant::now).elapsed() >= NO_PATH_WAIT {
                        return why;
                    }
                }
            }
        }
    }

    /// The coordinator's refusal of this node, while it stands.
    fn denied(&self) -> Option<String> {
        let s = self.inner.control.state.borrow();
        (!s.connected).then(|| s.denied.clone()).flatten()
    }

    /// Opens a stream to `service` on `peer`.
    pub async fn open_stream(
        &self,
        peer: &PublicKey,
        service: &str,
        session: Option<String>,
    ) -> Result<MeshStream> {
        // A revoked device: say so now, not after a peer that already
        // dropped it fails to answer.
        if let Some(reason) = self.denied() {
            return Err(Error::Refused(reason));
        }
        let info = self
            .inner
            .engine
            .peer(peer)
            .map(|p| p.info.read().expect("info").clone())
            .ok_or_else(|| Error::NotFound(format!("peer {} is not in the mesh", peer.short())))?;
        let header = StreamHeader {
            service: service.to_owned(),
            session,
        };
        for attempt in 0..2 {
            let conn = self.connection(&info).await?;
            match conn.open_bi().await {
                Ok((mut send, recv)) => {
                    quic::write_header(&mut send, &header).await?;
                    return Ok(quic::join(send, recv));
                }
                Err(e) if attempt == 0 => {
                    tracing::debug!(error = %e, "mesh connection went away; reconnecting");
                    self.inner.conns.lock().await.remove(&info.node_key);
                }
                Err(e) => return Err(Error::Unreachable(e.to_string())),
            }
        }
        unreachable!("two attempts")
    }

    /// The next stream a peer opened to this node.
    pub async fn accept(&self) -> Option<IncomingStream> {
        self.inner.incoming.lock().await.recv().await
    }

    /// Forwards a loopback port to `service` on `peer`: every TCP
    /// connection to the returned address becomes one mesh stream, and
    /// datagrams to the same port number on UDP go to the peer's
    /// [`MeshConfig::media_udp_port`] (default [`MEDIA_UDP_PORT`]). Dropping
    /// the [`Forward`] stops it and ends the connections it accepted.
    pub async fn forward(
        &self,
        peer: PublicKey,
        service: &str,
        session: Option<String>,
    ) -> Result<Forward> {
        self.forward_on(peer, service, session, std::net::Ipv4Addr::LOCALHOST.into())
            .await
    }

    /// [`Mesh::forward`] on a port of `ip` (an address of this machine)
    /// instead of loopback: a guest of this machine (a VM on its NAT, a
    /// container on its bridge) reaches the forward at its gateway address.
    pub async fn forward_on(
        &self,
        peer: PublicKey,
        service: &str,
        session: Option<String>,
        ip: std::net::IpAddr,
    ) -> Result<Forward> {
        let (tcp, udp) = bind_pair(ip).await?;
        let local = tcp.local_addr().map_err(|e| Error::Io(e.to_string()))?;
        let me = self.clone();
        let service = service.to_owned();
        let session2 = session.clone();
        // Ends this forward's connections when the forward is dropped:
        // aborting the accept loop alone left them running, each holding
        // its local socket while it waited for a peer that never answered.
        let stop = coord::tokio_util_cancel::Token::new();
        let stop2 = stop.clone();
        let inflight = Arc::new(tokio::sync::Semaphore::new(MAX_FORWARD_CONNECTIONS));
        let tcp_task = tokio::spawn(async move {
            loop {
                let conn = match tcp.accept().await {
                    Ok((conn, _)) => conn,
                    Err(e) => {
                        // Out of descriptors (EMFILE) fails every accept at
                        // once: back off instead of spinning.
                        tracing::debug!(error = %e, "mesh forward accept");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                // A forward serves a bounded number of connections at once:
                // past it a new one is closed at once (the client retries)
                // instead of piling up sockets behind a peer that is slow.
                let Ok(permit) = inflight.clone().try_acquire_owned() else {
                    tracing::debug!("mesh forward at its connection limit");
                    continue;
                };
                let me = me.clone();
                let service = service.clone();
                let session = session2.clone();
                let stop = stop2.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let serve = async {
                        // The client hanging up while the stream is still
                        // being dialled ends the connection now, not when
                        // the dial gives up (up to the connect timeout).
                        let opened = tokio::select! {
                            r = me.open_stream(&peer, &service, session) => r,
                            () = client_hung_up(&conn) => return,
                        };
                        match opened {
                            Ok(stream) => quic::splice(conn, stream).await,
                            // The process or the node is going away (a short
                            // `cua` run exiting): nothing to warn about.
                            Err(e) if stopping(&e, me.inner.shutdown.is_cancelled()) => {
                                tracing::debug!(error = %e, "mesh forward while stopping")
                            }
                            Err(e) => tracing::warn!(error = %e, "mesh forward"),
                        }
                    };
                    tokio::select! {
                        () = serve => {}
                        () = stop.cancelled() => {}
                    }
                });
            }
        });
        let udp_task = udp.map(|udp| {
            let me = self.clone();
            tokio::spawn(udp_client_forward(me, Arc::new(udp), peer))
        });
        Ok(Forward {
            local,
            tasks: [Some(tcp_task), udp_task].into_iter().flatten().collect(),
            stop,
        })
    }

    /// Serves mesh UDP `port` by relaying each peer flow to `target` (a
    /// local UDP service, e.g. QUIC media).
    pub fn serve_udp(&self, port: u16, target: SocketAddr) -> Result<()> {
        let sock = self
            .inner
            .engine
            .vnet
            .bind(port)
            .map_err(|e| Error::Io(e.to_string()))?;
        let flows = UdpFlows {
            started: Instant::now(),
            map: Arc::default(),
        };
        self.inner
            .udp_flows
            .lock()
            .expect("udp flows")
            .push(flows.clone());
        let task = tokio::spawn(udp_server_forward(sock, target, flows));
        self.inner.udp_services.lock().expect("udp").push(task);
        Ok(())
    }

    /// Peers that sent a datagram to a [`Mesh::serve_udp`] service (QUIC
    /// media) within `within`.
    pub fn udp_active_peers(&self, within: Duration) -> Vec<PublicKey> {
        let within = within.as_millis() as u64;
        let addrs: BTreeSet<std::net::Ipv6Addr> = self
            .inner
            .udp_flows
            .lock()
            .expect("udp flows")
            .iter()
            .flat_map(|f| {
                let now = f.started.elapsed().as_millis() as u64;
                f.map
                    .lock()
                    .expect("flows")
                    .iter()
                    .filter(|(_, flow)| {
                        now.saturating_sub(flow.last_ms.load(Ordering::Relaxed)) <= within
                    })
                    .map(|(src, _)| *src.ip())
                    .collect::<Vec<_>>()
            })
            .collect();
        if addrs.is_empty() {
            return Vec::new();
        }
        self.peers()
            .into_iter()
            .filter(|p| addrs.contains(&p.addr()))
            .map(|p| p.node_key)
            .collect()
    }

    /// Account mode, machines: reports the streams peers hold open now
    /// (a full snapshot) to the coordinator, which meters them as it
    /// meters its own HTTPS path. Sent only when it changed, and again
    /// after a reconnect; a coordinator that does not meter is sent
    /// nothing. Cheap to call often.
    pub fn report_usage(&self, peers: Vec<PeerUsage>) {
        self.inner.control.set_usage(peers);
    }

    /// Static mode: pairs this client with machine `machine_id` by proving
    /// its env token (the proof goes through the coordinator; the token does
    /// not).
    pub async fn pair(&self, machine_id: &str, env_token: &str) -> Result<()> {
        let ts = proto::now_secs();
        let proof = proto::pair_proof(env_token, machine_id, &self.node_key(), ts);
        self.inner
            .control
            .pair(machine_id, ts, proof, Duration::from_secs(15))
            .await
    }

    /// Static mode, machines: forgets an approved client and drops it now;
    /// returns whether it was approved. An error means the client is dropped
    /// but would be approved again after a restart: call again to save.
    pub fn revoke(&self, client: &PublicKey) -> Result<bool> {
        let Some(approved) = &self.inner.approved else {
            return Ok(false);
        };
        let saved = approved.remove(client);
        if !matches!(saved, Ok(false)) {
            self.inner.engine.remove_peer(client);
        }
        saved
    }

    /// Moves to new UDP ports (a network change) and re-discovers paths.
    pub async fn rebind(&self) -> Result<()> {
        self.inner
            .engine
            .rebind()
            .await
            .map_err(|e| Error::Io(e.to_string()))?;
        refresh_endpoints(&self.inner).await;
        Ok(())
    }

    /// Never use direct paths from now on (or again).
    pub fn set_relay_only(&self, on: bool) {
        self.inner.engine.set_relay_only(on);
    }

    /// Allows or forbids paths on the local network from now on (see
    /// [`MeshConfig::lan`]); forbidding forgets the ones learned.
    pub fn set_lan(&self, on: bool) {
        self.inner.engine.set_lan_allowed(on);
        // The coordinator and the peers it tells forget them too, now.
        if !on {
            advertise(&self.inner, None);
        }
    }

    /// Pins the path to every peer ([`crate::engine::Prefer`]); `auto`
    /// lifts the pin.
    pub fn set_prefer(&self, prefer: crate::engine::Prefer) {
        self.inner.engine.set_prefer(prefer);
    }

    /// The path pin.
    pub fn prefer(&self) -> crate::engine::Prefer {
        self.inner.engine.prefer()
    }

    /// Stops the node. Dropping its last [`Mesh`] does too.
    pub fn shutdown(&self) {
        self.inner.stop();
    }
}

/// Resolves when the peer of `conn` closed its end (EOF or reset). Bytes it
/// sent first are left unread for the splice.
async fn client_hung_up(conn: &TcpStream) {
    loop {
        match conn.ready(tokio::io::Interest::READABLE).await {
            Ok(r) if r.is_read_closed() => return,
            Ok(_) => {}
            Err(_) => return,
        }
        // Readable with data (not EOF): look again shortly; the bytes stay
        // queued for the splice.
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Whether a forward's failure only means this node is stopping: it was
/// shut down, or the QUIC endpoint is (the runtime is ending).
fn stopping(e: &Error, shut_down: bool) -> bool {
    shut_down || matches!(e, Error::Unreachable(m) if m.contains("endpoint stopping"))
}

/// The coordinator connection runs on its own and would reconnect for good:
/// a node nobody can use any more (a start that was given up, say) would keep
/// taking the connection from the next one with the same identity.
impl Drop for Inner {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Inner {
    fn stop(&self) {
        self.shutdown.cancel();
        self.endpoint.close(0u32.into(), b"shutdown");
        self.engine.shutdown();
        for t in self.udp_services.lock().expect("udp").drain(..) {
            t.abort();
        }
    }

    fn control_endpoints(&self) -> Vec<SocketAddr> {
        self.endpoints.lock().expect("endpoints").clone()
    }
}

/// A loopback forward ([`Mesh::forward`]).
#[derive(Debug)]
pub struct Forward {
    /// Where to connect (TCP, and UDP on the same port when it was free).
    pub local: SocketAddr,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    /// Ends the connections it accepted.
    stop: coord::tokio_util_cancel::Token,
}

impl Forward {
    /// Stops the forward and waits until its TCP port refuses: dropping it
    /// only asks its tasks to stop, so the listener can accept for a
    /// moment after the drop returns. Every task is aborted before the
    /// first wait, so a caller that gives up early leaks none of them.
    /// (UDP flows still being read may hold the UDP port a moment longer.)
    pub async fn close(mut self) {
        self.stop.cancel();
        let tasks = std::mem::take(&mut self.tasks);
        for t in &tasks {
            t.abort();
        }
        for t in tasks {
            let _ = t.await;
        }
    }
}

impl Drop for Forward {
    fn drop(&mut self) {
        self.stop.cancel();
        for t in &self.tasks {
            t.abort();
        }
    }
}

/// A TCP listener and a UDP socket on one port of `ip`. TCP and UDP have
/// separate port spaces, and Windows excludes ranges per protocol and hands
/// ports out in order, so TCP-first picks can all land in a block that
/// refuses UDP: picks alternate which protocol chooses the number, and
/// refused ones stay bound until the end so they are not handed out again.
async fn bind_pair(ip: std::net::IpAddr) -> Result<(TcpListener, Option<UdpSocket>)> {
    let io = |e: std::io::Error| Error::Io(e.to_string());
    let mut refused_tcp = Vec::new();
    let mut refused_udp = Vec::new();
    let mut last_err = None;
    for pick in 0..16 {
        if pick % 2 == 0 {
            let tcp = TcpListener::bind((ip, 0)).await.map_err(io)?;
            let port = tcp.local_addr().map_err(io)?.port();
            match UdpSocket::bind((ip, port)).await {
                Ok(udp) => return Ok((tcp, Some(udp))),
                Err(e) => {
                    last_err = Some(e);
                    refused_tcp.push(tcp);
                }
            }
        } else if let Ok(udp) = UdpSocket::bind((ip, 0)).await {
            let port = udp.local_addr().map_err(io)?.port();
            match TcpListener::bind((ip, port)).await {
                Ok(tcp) => return Ok((tcp, Some(udp))),
                Err(e) => {
                    last_err = Some(e);
                    refused_udp.push(udp);
                }
            }
        }
    }
    tracing::warn!(
        %ip, error = ?last_err,
        "mesh forward without UDP: no port free for both TCP and UDP"
    );
    let tcp = TcpListener::bind((ip, 0)).await.map_err(io)?;
    Ok((tcp, None))
}

async fn accept_loop(
    inner: std::sync::Weak<Inner>,
    endpoint: quinn::Endpoint,
    tx: mpsc::Sender<IncomingStream>,
    serves: bool,
) {
    while let Some(incoming) = endpoint.accept().await {
        if !serves {
            incoming.refuse();
            continue;
        }
        let inner = inner.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
            let Ok(conn) = incoming.await else { return };
            let SocketAddr::V6(remote) = conn.remote_address() else {
                return;
            };
            {
                let Some(strong) = inner.upgrade() else {
                    return;
                };
                let Some(peer) = strong.engine.peer_by_addr(remote.ip()) else {
                    conn.close(1u32.into(), b"not a peer");
                    return;
                };
                let (key, access) = {
                    let info = peer.info.read().expect("info");
                    (info.node_key, access_of(&info))
                };
                {
                    let mut inbound = strong.inbound.lock().expect("inbound");
                    inbound.retain(|i| i.conn.close_reason().is_none());
                    if inbound.iter().filter(|i| i.peer == key).count() >= MAX_PEER_CONNECTIONS
                        && let Some(oldest) = inbound.iter().position(|i| i.peer == key)
                    {
                        let old = inbound.remove(oldest);
                        old.conn.close(4u32.into(), b"too many connections");
                    }
                    inbound.push(Inbound {
                        peer: key,
                        access,
                        conn: conn.clone(),
                    });
                }
                // The map may have changed just before the push, too early
                // for `prune_loop` to see this connection.
                cut_stale(&strong);
            }
            loop {
                let Ok((send, mut recv)) = conn.accept_bi().await else {
                    return;
                };
                // The peer is whoever owns the source address: WireGuard
                // already authenticated it.
                let Some(strong) = inner.upgrade() else {
                    return;
                };
                let Some(peer) = strong.engine.peer_by_addr(remote.ip()) else {
                    conn.close(1u32.into(), b"not a peer");
                    return;
                };
                let info = peer.info.read().expect("info").clone();
                drop(strong);
                let tx = tx.clone();
                tokio::spawn(async move {
                    let header = match tokio::time::timeout(
                        Duration::from_secs(10),
                        quic::read_header(&mut recv),
                    )
                    .await
                    {
                        Ok(Ok(h)) => h,
                        _ => return,
                    };
                    let _ = tx
                        .send(IncomingStream {
                            peer: info,
                            header,
                            stream: quic::join(send, recv),
                        })
                        .await;
                });
            }
        });
    }
}

/// Closes every connection when the coordinator refuses this node (a
/// revoked device): its peers have dropped it, so open streams would only
/// hang until the idle timeout.
async fn denial_loop(
    inner: std::sync::Weak<Inner>,
    mut rx: tokio::sync::watch::Receiver<coord::ControlState>,
) {
    while rx.changed().await.is_ok() {
        let denied = {
            let s = rx.borrow_and_update();
            !s.connected && s.denied.is_some()
        };
        if !denied {
            continue;
        }
        let Some(inner) = inner.upgrade() else { return };
        for (_, c) in inner.conns.lock().await.drain() {
            c.close(3u32.into(), b"device refused");
        }
        for i in inner.inbound.lock().expect("inbound").drain(..) {
            i.conn.close(3u32.into(), b"device refused");
        }
    }
}

/// Closes the connections no path carries once the relay stopped forwarding
/// ([`ControlState::relay_unavailable`]): their streams would hang until the
/// idle timeout, and the next one would join them instead of hearing why.
async fn stranded_loop(
    inner: std::sync::Weak<Inner>,
    mut rx: tokio::sync::watch::Receiver<coord::ControlState>,
) {
    loop {
        if rx
            .wait_for(|s| s.relay_unavailable.is_some())
            .await
            .is_err()
        {
            return;
        }
        let mut since: Option<Instant> = None;
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let Some(inner) = inner.upgrade() else { return };
            let why = inner.control.state.borrow().relay_unavailable.clone();
            let Some(why) = why else { break };
            if !inner.engine.relay_held() {
                // It did not repeat itself: nothing to watch until it does.
                // Looked at again under the state's lock, which a new notice
                // takes after it set the hold.
                inner.control.state.send_if_modified(|s| {
                    !inner.engine.relay_held() && s.relay_unavailable.take().is_some()
                });
                break;
            }
            if since.get_or_insert_with(Instant::now).elapsed() < NO_PATH_WAIT {
                continue;
            }
            let stranded = |peer: &PublicKey| {
                !inner
                    .engine
                    .peer(peer)
                    .is_some_and(|p| matches!(p.path(), Path::Direct(_)))
            };
            inner.conns.lock().await.retain(|peer, c| {
                let gone = stranded(peer);
                if gone {
                    c.close(6u32.into(), why.as_bytes());
                }
                !gone
            });
            inner.inbound.lock().expect("inbound").retain(|i| {
                let gone = stranded(&i.peer);
                if gone {
                    i.conn.close(6u32.into(), why.as_bytes());
                }
                !gone
            });
        }
    }
}

/// Ends the connections whose peer left the map (a share revoked, a device
/// removed) or has other access by now (a role changed): a stream keeps the
/// access it was opened with, so it is cut at once and the peer opens a new
/// one with what it may do now.
fn cut_stale(inner: &Inner) {
    // Held first: every connection in it is older than the map read next.
    let mut inbound = inner.inbound.lock().expect("inbound");
    let current: HashMap<PublicKey, Access> = inner
        .engine
        .peers()
        .iter()
        .map(|p| {
            let info = p.info.read().expect("info");
            (info.node_key, access_of(&info))
        })
        .collect();
    inbound.retain(|i| {
        if i.conn.close_reason().is_some() {
            return false;
        }
        match current.get(&i.peer) {
            Some(access) if *access == i.access => true,
            Some(_) => {
                i.conn.close(5u32.into(), b"access changed");
                false
            }
            None => {
                i.conn.close(2u32.into(), b"peer removed");
                false
            }
        }
    });
}

async fn prune_loop(inner: std::sync::Weak<Inner>, mut rx: tokio::sync::watch::Receiver<u64>) {
    while rx.changed().await.is_ok() {
        let Some(inner) = inner.upgrade() else { return };
        let current: BTreeSet<PublicKey> = inner.engine.peers().iter().map(|p| p.key()).collect();
        let mut conns = inner.conns.lock().await;
        conns.retain(|k, c| {
            let keep = current.contains(k);
            if !keep {
                c.close(2u32.into(), b"peer removed");
            }
            keep
        });
        drop(conns);
        inner
            .connecting
            .lock()
            .expect("connecting")
            .retain(|k, _| current.contains(k));
        cut_stale(&inner);
    }
}

/// An address of another overlay network's tunnel: Tailscale's
/// 100.64.0.0/10 or fd7a:115c:a1e0::/48 on its interface (`tailscale0`,
/// a macOS `utun`, Windows' `Tailscale`). Never a mesh endpoint: a path
/// through it is a tunnel in a tunnel, and often runs through that
/// network's own relays (DERP), slower than this mesh's relay.
fn is_overlay(name: &str, ip: IpAddr) -> bool {
    let name = name.to_ascii_lowercase();
    if !(name.starts_with("tailscale") || name.starts_with("utun")) {
        return false;
    }
    match ip {
        IpAddr::V4(a) => {
            let o = a.octets();
            o[0] == 100 && (o[1] & 0xc0) == 64
        }
        IpAddr::V6(a) => {
            let s = a.segments();
            s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
        }
    }
}

fn interface_endpoints(v4: u16, v6: Option<u16>) -> Vec<SocketAddr> {
    let mut out = Vec::new();
    if let Ok(ifs) = if_addrs::get_if_addrs() {
        for i in ifs {
            if i.is_loopback() || is_overlay(&i.name, i.ip()) {
                continue;
            }
            match i.ip() {
                IpAddr::V4(a) if !a.is_link_local() && !a.is_unspecified() => {
                    out.push(SocketAddr::new(IpAddr::V4(a), v4));
                }
                IpAddr::V6(a) => {
                    let s = a.segments();
                    let link_local = (s[0] & 0xffc0) == 0xfe80;
                    if let Some(p) = v6
                        && !link_local
                        && !a.is_unspecified()
                        && !crate::key::is_mesh_addr(&a)
                    {
                        out.push(SocketAddr::new(IpAddr::V6(a), p));
                    }
                }
                _ => {}
            }
        }
    }
    out
}

async fn resolve(server: &str) -> Option<SocketAddr> {
    tokio::net::lookup_host(server)
        .await
        .ok()?
        .find(SocketAddr::is_ipv4)
}

async fn refresh_endpoints(inner: &Arc<Inner>) -> Vec<SocketAddr> {
    let (v4, v6) = inner.engine.local_ports();
    let mut eps = interface_endpoints(v4, v6);
    let mut servers: Vec<String> = inner.control.state.borrow().stun.clone();
    servers.extend(inner.stun.iter().cloned());
    for s in servers.iter().take(4) {
        let t = std::time::Instant::now();
        let addr = resolve(s).await;
        let resolved = t.elapsed();
        let mapped = match addr {
            Some(addr) => inner.engine.stun(addr, Duration::from_secs(2)).await,
            None => None,
        };
        tracing::debug!(server = %s, ?resolved, took = ?t.elapsed(), ?mapped, "stun");
        if let Some(mapped) = mapped
            && !eps.contains(&mapped)
        {
            eps.push(mapped);
        }
    }
    eps.sort();
    eps.dedup();
    advertise(inner, Some(eps))
}

/// Advertises `found` (`None`: what is advertised already) to the peers and
/// the coordinator, without the addresses this node may not use. One at a
/// time, so a refresh that began before the local network was forbidden
/// cannot bring its addresses back.
fn advertise(inner: &Inner, found: Option<Vec<SocketAddr>>) -> Vec<SocketAddr> {
    let mut endpoints = inner.endpoints.lock().expect("endpoints");
    if let Some(found) = found {
        *endpoints = found;
    }
    endpoints.retain(|a| inner.engine.may_use(a));
    inner.engine.set_local_endpoints(endpoints.clone());
    inner.control.set_endpoints(endpoints.clone());
    endpoints.clone()
}

async fn discovery_loop(inner: std::sync::Weak<Inner>) {
    let mut last_ifs: Vec<SocketAddr> = Vec::new();
    let mut last_full = None::<tokio::time::Instant>;
    let mut was_connected = false;
    loop {
        let Some(strong) = inner.upgrade() else {
            return;
        };
        if strong.shutdown.is_cancelled() {
            return;
        }
        let (v4, v6) = strong.engine.local_ports();
        let ifs = interface_endpoints(v4, v6);
        let connected = strong.control.state.borrow().connected;
        let changed = ifs != last_ifs;
        if changed && !last_ifs.is_empty() {
            // The network changed under us (roaming, Wi-Fi to Ethernet):
            // stop trusting direct paths and find new ones.
            tracing::info!("network change: re-discovering mesh paths");
            strong.engine.forget_paths();
            strong.failed_dials.lock().expect("failed dials").clear();
        }
        let due = last_full.is_none_or(|t| t.elapsed() > Duration::from_secs(30));
        if changed || due || (connected && !was_connected) {
            refresh_endpoints(&strong).await;
            last_full = Some(tokio::time::Instant::now());
            last_ifs = ifs;
        }
        was_connected = connected;
        let shutdown = strong.shutdown.clone();
        let mut state = strong.control.state.subscribe();
        drop(strong);
        // Every 2 s, or at once when the coordinator connection changes
        // (a fresh connection learns its public endpoint right away).
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            _ = state.wait_for(|s| s.connected != connected) => {}
            _ = shutdown.cancelled() => return,
        }
    }
}

/// One local source of a client forward.
struct ClientFlow {
    sock: Arc<VSocket>,
    /// When the source last sent.
    last: tokio::time::Instant,
    /// Its replies' task.
    replies: tokio::task::AbortHandle,
}

impl Drop for ClientFlow {
    fn drop(&mut self) {
        self.replies.abort();
    }
}

/// UDP flows of a client forward, by local source.
type Flows = HashMap<SocketAddr, ClientFlow>;

/// Flows one client forward holds: what the peer keeps for this node anyway
/// ([`MAX_PEER_UDP_FLOWS`]). Each costs a mesh port, its queue and a task, and
/// whoever reaches the forward only picks a source port.
const MAX_FORWARD_FLOWS: usize = MAX_PEER_UDP_FLOWS;

async fn udp_client_forward(mesh: Mesh, local: Arc<UdpSocket>, peer: PublicKey) {
    // One mesh socket per local source, so replies find their way back.
    let flows: Arc<Mutex<Flows>> = Arc::default();
    // The per-flow readers hold the local socket: they end with this task
    // (the forward being dropped), not 180 s later.
    let mut readers = tokio::task::JoinSet::new();
    let mut buf = vec![0u8; 65_535];
    loop {
        while readers.try_join_next().is_some() {}
        let Ok((n, src)) = local.recv_from(&mut buf).await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let Some(info) = mesh
            .inner
            .engine
            .peer(&peer)
            .map(|p| p.info.read().expect("info").clone())
        else {
            continue;
        };
        mesh.inner.engine.want(&peer);
        let dst = SocketAddrV6::new(info.addr(), mesh.inner.media_udp_port, 0, 0);
        let sock = {
            let mut f = flows.lock().expect("flows");
            f.retain(|_, flow| flow.last.elapsed() < Duration::from_secs(180));
            match f.get_mut(&src) {
                Some(flow) => {
                    flow.last = tokio::time::Instant::now();
                    flow.sock.clone()
                }
                None => {
                    if f.len() >= MAX_FORWARD_FLOWS
                        && let Some(idlest) =
                            f.iter().min_by_key(|(_, flow)| flow.last).map(|(s, _)| *s)
                    {
                        f.remove(&idlest);
                    }
                    let Ok(s) = mesh.inner.engine.vnet.bind(0) else {
                        continue;
                    };
                    let back = local.clone();
                    let reader = s.clone();
                    let flows = flows.clone();
                    let replies = readers.spawn(async move {
                        loop {
                            let r =
                                tokio::time::timeout(Duration::from_secs(180), reader.recv_from())
                                    .await;
                            match r {
                                Ok(Ok((data, _))) => {
                                    let _ = back.send_to(&data, src).await;
                                }
                                _ => {
                                    // Only this flow, not one that replaced it.
                                    let mut f = flows.lock().expect("flows");
                                    if f.get(&src)
                                        .is_some_and(|flow| Arc::ptr_eq(&flow.sock, &reader))
                                    {
                                        f.remove(&src);
                                    }
                                    return;
                                }
                            }
                        }
                    });
                    f.insert(
                        src,
                        ClientFlow {
                            sock: s.clone(),
                            last: tokio::time::Instant::now(),
                            replies,
                        },
                    );
                    s
                }
            }
        };
        let _ = sock.send_to(&buf[..n], dst);
    }
}

/// One peer flow of a [`Mesh::serve_udp`] service.
struct UdpFlow {
    local: Arc<UdpSocket>,
    /// When the peer last sent on it (ms since the service started).
    last_ms: AtomicU64,
    /// Its replies' task.
    replies: tokio::task::AbortHandle,
}

impl Drop for UdpFlow {
    fn drop(&mut self) {
        self.replies.abort();
    }
}

/// Flows one peer may hold on a [`Mesh::serve_udp`] service. Each costs this
/// machine a socket and a task, and the peer only picks a source port.
const MAX_PEER_UDP_FLOWS: usize = 64;
/// ... and all peers together.
const MAX_UDP_FLOWS: usize = 512;

/// Makes room for a new flow from `src`: at a limit, the peer's own longest
/// idle flow goes. `false`: the service is full of other peers' flows.
fn make_room(flows: &mut HashMap<SocketAddrV6, Arc<UdpFlow>>, src: &SocketAddrV6) -> bool {
    let theirs = flows.keys().filter(|s| s.ip() == src.ip()).count();
    if theirs < MAX_PEER_UDP_FLOWS && flows.len() < MAX_UDP_FLOWS {
        return true;
    }
    let idlest = flows
        .iter()
        .filter(|(s, _)| s.ip() == src.ip())
        .min_by_key(|(_, f)| f.last_ms.load(Ordering::Relaxed))
        .map(|(s, _)| *s);
    idlest.is_some_and(|s| flows.remove(&s).is_some())
}

/// A [`Mesh::serve_udp`] service's flows by peer address.
#[derive(Clone)]
struct UdpFlows {
    started: Instant,
    map: Arc<Mutex<HashMap<SocketAddrV6, Arc<UdpFlow>>>>,
}

async fn udp_server_forward(sock: Arc<VSocket>, target: SocketAddr, flows: UdpFlows) {
    let started = flows.started;
    let flows = flows.map;
    // The flows' tasks end with the service, not when they are next idle.
    let mut replies = tokio::task::JoinSet::new();
    loop {
        while replies.try_join_next().is_some() {}
        let Ok((data, src)) = sock.recv_from().await else {
            return;
        };
        let now_ms = started.elapsed().as_millis() as u64;
        let local = {
            let existing = flows.lock().expect("flows").get(&src).cloned();
            match existing {
                Some(f) => {
                    f.last_ms.store(now_ms, Ordering::Relaxed);
                    f.local.clone()
                }
                None => {
                    if !make_room(&mut flows.lock().expect("flows"), &src) {
                        continue;
                    }
                    let bind = if target.is_ipv4() {
                        "127.0.0.1:0"
                    } else {
                        "[::1]:0"
                    };
                    let Ok(l) = UdpSocket::bind(bind).await else {
                        continue;
                    };
                    if l.connect(target).await.is_err() {
                        continue;
                    }
                    let l = Arc::new(l);
                    let back = sock.clone();
                    let reader = l.clone();
                    let map = flows.clone();
                    let replies = replies.spawn(async move {
                        let mut buf = vec![0u8; 65_535];
                        loop {
                            match tokio::time::timeout(
                                Duration::from_secs(180),
                                reader.recv(&mut buf),
                            )
                            .await
                            {
                                Ok(Ok(n)) => {
                                    let _ = back.send_to(&buf[..n], src);
                                }
                                _ => {
                                    // Only this flow, not one that replaced it.
                                    let mut f = map.lock().expect("flows");
                                    if f.get(&src).is_some_and(|f| Arc::ptr_eq(&f.local, &reader)) {
                                        f.remove(&src);
                                    }
                                    return;
                                }
                            }
                        }
                    });
                    flows.lock().expect("flows").insert(
                        src,
                        Arc::new(UdpFlow {
                            local: l.clone(),
                            last_ms: AtomicU64::new(now_ms),
                            replies,
                        }),
                    );
                    l
                }
            }
        };
        let _ = local.send(&data).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A start that fails lets go of the UDP port it had bound.
    #[tokio::test]
    async fn a_failed_start_releases_its_sockets() {
        let dir = tempfile::tempdir().unwrap();
        let approved = dir.path().join("approved.json");
        std::fs::write(&approved, b"[\"cut off").unwrap();
        let port = {
            let free = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
            free.local_addr().unwrap().port()
        };
        let mut cfg = MeshConfig::new(
            "http://127.0.0.1:9",
            NodeKind::Machine,
            None,
            crate::static_auth(Vec::new()),
        );
        cfg.listen_port = port;
        cfg.approved_path = Some(approved);
        Mesh::start(cfg).await.unwrap_err();
        for _ in 0..50 {
            if std::net::UdpSocket::bind(("0.0.0.0", port)).is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("port {port} is still bound");
    }

    #[test]
    fn approvals_that_cannot_be_read_are_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("approved.json");
        assert!(Approved::load(Some(path.clone())).is_ok(), "missing: empty");
        std::fs::write(&path, b"[\"cut off").unwrap();
        assert!(Approved::load(Some(path.clone())).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"[\"cut off");
    }

    #[test]
    fn a_revocation_that_could_not_be_saved_says_so_and_can_be_repeated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mesh/approved.json");
        let approved = Approved::load(Some(path.clone())).unwrap();
        let k = crate::key::SecretKey::generate().public();
        approved.add(k).unwrap();
        // The directory is replaced by a file: nothing can be saved.
        std::fs::rename(dir.path().join("mesh"), dir.path().join("away")).unwrap();
        std::fs::write(dir.path().join("mesh"), b"").unwrap();
        assert!(approved.remove(&k).is_err());
        assert!(!approved.contains(&k), "revoked in this process anyway");
        std::fs::remove_file(dir.path().join("mesh")).unwrap();
        std::fs::rename(dir.path().join("away"), dir.path().join("mesh")).unwrap();
        assert!(!approved.remove(&k).unwrap());
        assert!(!Approved::load(Some(path)).unwrap().contains(&k));
    }

    #[test]
    fn concurrent_changes_never_bring_a_revoked_key_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("approved.json");
        let approved = Approved::load(Some(path.clone())).unwrap();
        for round in 0..20 {
            let keys: Vec<_> = (0..8)
                .map(|_| crate::key::SecretKey::generate().public())
                .collect();
            for k in &keys {
                approved.add(*k).unwrap();
            }
            // All revoked at the same moment.
            let start = std::sync::Barrier::new(keys.len());
            std::thread::scope(|s| {
                for k in &keys {
                    let (approved, start) = (&approved, &start);
                    s.spawn(move || {
                        start.wait();
                        approved.remove(k).unwrap();
                    });
                }
            });
            let saved = Approved::load(Some(path.clone())).unwrap();
            let back = keys.iter().filter(|k| saved.contains(k)).count();
            assert_eq!(back, 0, "round {round}");
        }
    }

    #[tokio::test]
    async fn a_peer_cannot_open_udp_flows_without_end() {
        let identity = NodeIdentity::generate().unwrap();
        let addr = identity.addr();
        let e = Engine::new(identity, 0, true).await.unwrap();
        let target = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let flows = UdpFlows {
            started: Instant::now(),
            map: Arc::default(),
        };
        let sock = e.vnet.bind(MEDIA_UDP_PORT).unwrap();
        let task = tokio::spawn(udp_server_forward(
            sock,
            target.local_addr().unwrap(),
            flows.clone(),
        ));
        let peer = crate::key::SecretKey::generate().public().mesh_addr();
        let me = SocketAddrV6::new(addr, MEDIA_UDP_PORT, 0, 0);
        let mut buf = [0u8; 16];
        for port in 1..=300u16 {
            let from = SocketAddrV6::new(peer, port, 0, 0);
            let packet = crate::packet::build_udp(from, me, b"hi").unwrap();
            assert!(e.vnet.deliver(&packet));
            // Every new flow still works.
            tokio::time::timeout(Duration::from_secs(5), target.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
        }
        assert!(flows.map.lock().unwrap().len() <= 64);
        assert!(
            flows
                .map
                .lock()
                .unwrap()
                .contains_key(&SocketAddrV6::new(peer, 300, 0, 0))
        );
        task.abort();
    }

    #[test]
    fn a_stopping_node_is_not_a_warning() {
        let stopping_endpoint = Error::Unreachable("quic connect: endpoint stopping".into());
        assert!(stopping(&stopping_endpoint, false));
        assert!(stopping(&Error::Refused("revoked".into()), true));
        assert!(!stopping(&Error::Refused("revoked".into()), false));
        assert!(!stopping(&Error::Unreachable("timed out".into()), false));
    }

    #[test]
    fn tailscale_tunnel_addresses_are_not_mesh_endpoints() {
        let v4 = |s: &str| IpAddr::V4(s.parse().unwrap());
        let v6 = |s: &str| IpAddr::V6(s.parse().unwrap());
        assert!(is_overlay("utun4", v4("100.101.102.103")));
        assert!(is_overlay("tailscale0", v4("100.127.1.2")));
        assert!(is_overlay("Tailscale", v6("fd7a:115c:a1e0::7b38:3e77")));
        // The same ranges elsewhere (a cloud VPC using 100.64/10) stay.
        assert!(!is_overlay("eth0", v4("100.101.102.103")));
        // Other addresses on a tunnel interface stay (another VPN's).
        assert!(!is_overlay("utun2", v4("10.8.0.2")));
        assert!(!is_overlay("utun4", v4("100.128.0.1")));
        assert!(!is_overlay("en0", v4("192.168.1.100")));
    }

    #[tokio::test]
    async fn wait_ready_distinguishes_connected_waiting_for_netmap() {
        use futures_util::{SinkExt as _, StreamExt as _};
        use tokio_tungstenite::tungstenite::Message as WsMessage;

        // 1. Coordinator accepts, welcomes and answers Ping with Pong, but never sends Netmap.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let (mut sink, mut stream) = ws.split();
            let server_key = crate::key::SecretKey::generate();
            let challenge = proto::ServerMsg::Challenge {
                version: proto::VERSION,
                server_key: server_key.public(),
                nonce: "00".repeat(16),
            };
            sink.send(WsMessage::Text(
                serde_json::to_string(&challenge).unwrap().into(),
            ))
            .await
            .unwrap();
            let Some(Ok(WsMessage::Text(raw))) = stream.next().await else {
                panic!("expected hello");
            };
            let proto::ClientMsg::Hello { node_key, .. } = serde_json::from_str(&raw).unwrap()
            else {
                panic!("expected hello variant");
            };
            let welcome = proto::ServerMsg::Welcome {
                version: proto::VERSION,
                addr: node_key.mesh_addr(),
                mode: proto::Mode::Account,
                stun: Vec::new(),
                usage: 0,
            };
            sink.send(WsMessage::Text(
                serde_json::to_string(&welcome).unwrap().into(),
            ))
            .await
            .unwrap();
            while let Some(Ok(WsMessage::Text(raw))) = stream.next().await {
                if matches!(serde_json::from_str(&raw), Ok(proto::ClientMsg::Ping)) {
                    sink.send(WsMessage::Text(
                        serde_json::to_string(&proto::ServerMsg::Pong)
                            .unwrap()
                            .into(),
                    ))
                    .await
                    .unwrap();
                }
            }
        });
        let mut cfg = MeshConfig::new(
            format!("http://{addr}"),
            NodeKind::Client,
            None,
            crate::static_auth(Vec::new()),
        );
        cfg.relay_only = true;
        let mesh = Mesh::start(cfg).await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !mesh.control_state().connected {
            assert!(
                tokio::time::Instant::now() < deadline,
                "node never reached connected state"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let err = mesh
            .wait_ready(Duration::from_millis(150))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(mesh.control_state().connected, "welcomed");
        assert!(!mesh.control_state().has_netmap, "no netmap yet");
        assert!(
            msg.contains("the mesh coordinator did not answer")
                && msg.contains("waiting for the initial network map"),
            "unexpected error: {msg}"
        );
        mesh.shutdown();
        server.abort();

        // 2. Listener accepts TCP and never replies: generic timeout message.
        let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let silent_addr = silent.local_addr().unwrap();
        let _hold = tokio::spawn(async move {
            let (_tcp, _) = silent.accept().await.unwrap();
            std::future::pending::<()>().await;
        });
        let mut cfg = MeshConfig::new(
            format!("http://{silent_addr}"),
            NodeKind::Client,
            None,
            crate::static_auth(Vec::new()),
        );
        cfg.relay_only = true;
        let mesh = Mesh::start(cfg).await.unwrap();
        let err = mesh
            .wait_ready(Duration::from_millis(200))
            .await
            .unwrap_err();
        assert_eq!(
            err,
            Error::Unreachable("the mesh coordinator did not answer".into())
        );
        mesh.shutdown();
    }

    #[tokio::test]
    async fn wait_ready_short_circuits_on_unsupported() {
        use futures_util::{SinkExt as _, StreamExt as _};
        use tokio_tungstenite::tungstenite::Message as WsMessage;

        // 1. Coordinator speaks an unsupported protocol version: sets
        // `s.unsupported = true` with a message that does not contain
        // "no mesh coordinator". `wait_ready` must return immediately.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let (mut sink, mut stream) = ws.split();
            let server_key = crate::key::SecretKey::generate();
            let challenge = proto::ServerMsg::Challenge {
                version: proto::VERSION + 1,
                server_key: server_key.public(),
                nonce: "00".repeat(16),
            };
            sink.send(WsMessage::Text(
                serde_json::to_string(&challenge).unwrap().into(),
            ))
            .await
            .unwrap();
            let _ = stream.next().await;
        });
        let mut cfg = MeshConfig::new(
            format!("http://{addr}"),
            NodeKind::Client,
            None,
            crate::static_auth(Vec::new()),
        );
        cfg.relay_only = true;
        let mesh = Mesh::start(cfg).await.unwrap();
        let started = Instant::now();
        let err = mesh.wait_ready(Duration::from_secs(10)).await.unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "wait_ready waited too long on unsupported coordinator: {:?}",
            started.elapsed()
        );
        assert!(mesh.control_state().unsupported);
        match err {
            Error::Unsupported(msg) => assert!(msg.contains("speaks mesh v"), "{msg}"),
            other => panic!("expected Error::Unsupported, got {other:?}"),
        }
        mesh.shutdown();
        server.abort();

        // 2. Setting `s.unsupported = true` with no `last_error` still wakes
        // and returns `Error::Unsupported` immediately.
        let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let silent_addr = silent.local_addr().unwrap();
        let _hold = tokio::spawn(async move {
            let (_tcp, _) = silent.accept().await.unwrap();
            std::future::pending::<()>().await;
        });
        let mut cfg = MeshConfig::new(
            format!("http://{silent_addr}"),
            NodeKind::Client,
            None,
            crate::static_auth(Vec::new()),
        );
        cfg.relay_only = true;
        let mesh = Mesh::start(cfg).await.unwrap();
        let state = mesh.inner.control.state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            state.send_modify(|s| {
                s.unsupported = true;
                s.last_error = None;
            });
        });
        let started = Instant::now();
        let err = mesh.wait_ready(Duration::from_secs(10)).await.unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(
            err,
            Error::Unsupported("the relay has no mesh coordinator".into())
        );
        mesh.shutdown();
    }
}

#[cfg(all(test, feature = "testing"))]
mod limit_tests {
    use super::*;
    use crate::testing::FakeCoordinator;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    async fn node(coord: &FakeCoordinator, kind: NodeKind) -> Mesh {
        let headers = match kind {
            NodeKind::Machine => vec![("x-cua-machine-id".to_owned(), "machine-m".to_owned())],
            NodeKind::Client => Vec::new(),
        };
        let mut cfg = MeshConfig::new(coord.url.clone(), kind, None, crate::static_auth(headers));
        cfg.relay_only = true;
        let m = Mesh::start(cfg).await.unwrap();
        m.wait_ready(Duration::from_secs(10)).await.unwrap();
        m
    }

    async fn pair() -> (FakeCoordinator, Mesh, Mesh, PeerInfo) {
        let coord = FakeCoordinator::start(proto::Mode::Account).await;
        let machine = node(&coord, NodeKind::Machine).await;
        let client = node(&coord, NodeKind::Client).await;
        let info = client
            .wait_machine("machine-m", Duration::from_secs(10))
            .await
            .unwrap();
        (coord, machine, client, info)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_peer_cannot_hold_connections_without_end() {
        let (_coord, machine, client, info) = pair().await;
        let mut held = Vec::new();
        for _ in 0..24 {
            let c = quic::connect(&client.inner.endpoint, info.addr(), &info.quic_pin)
                .await
                .unwrap();
            // Accepted once a stream on it arrives.
            let (mut send, recv) = c.open_bi().await.unwrap();
            let header = StreamHeader {
                service: "echo".into(),
                session: None,
            };
            quic::write_header(&mut send, &header).await.unwrap();
            tokio::time::timeout(Duration::from_secs(10), machine.accept())
                .await
                .unwrap()
                .unwrap();
            held.push((c, send, recv));
        }
        let open = || held.iter().filter(|h| h.0.close_reason().is_none()).count();
        for _ in 0..100 {
            if open() <= 16 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(open(), 16);
        assert!(held[23].0.close_reason().is_none(), "the newest stays");
        client.shutdown();
        machine.shutdown();
    }

    /// A machine that died and started again (same identity) knows nothing of
    /// the connections its peers still hold to it. They find out and dial it
    /// again, rather than hang until the connection's idle timeout.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_restarted_machine_is_reached_before_the_idle_timeout() {
        async fn start(coord: &FakeCoordinator, identity: &std::path::Path) -> Mesh {
            let mut cfg = MeshConfig::new(
                coord.url.clone(),
                NodeKind::Machine,
                Some(identity.to_owned()),
                crate::static_auth(vec![("x-cua-machine-id".into(), "machine-m".into())]),
            );
            cfg.relay_only = true;
            let m = Mesh::start(cfg).await.unwrap();
            m.wait_ready(Duration::from_secs(10)).await.unwrap();
            let serving = m.clone();
            tokio::spawn(async move {
                while let Some(i) = serving.accept().await {
                    tokio::spawn(async move {
                        let (mut r, mut w) = tokio::io::split(i.stream);
                        let _ = tokio::io::copy(&mut r, &mut w).await;
                    });
                }
            });
            m
        }
        async fn echoed(client: &Mesh, key: &PublicKey) -> bool {
            let echo = async {
                let mut s = client.open_stream(key, "echo", None).await.ok()?;
                s.write_all(b"ping").await.ok()?;
                let mut got = [0u8; 4];
                s.read_exact(&mut got).await.ok()?;
                (&got == b"ping").then_some(())
            };
            let answer = tokio::time::timeout(Duration::from_secs(3), echo).await;
            matches!(answer, Ok(Some(())))
        }
        let dir = tempfile::tempdir().unwrap();
        let identity = dir.path().join("m.json");
        let coord = FakeCoordinator::start(proto::Mode::Account).await;
        let machine = start(&coord, &identity).await;
        let client = node(&coord, NodeKind::Client).await;
        let key = client
            .wait_machine("machine-m", Duration::from_secs(10))
            .await
            .unwrap()
            .node_key;
        assert!(echoed(&client, &key).await);

        // It dies: nothing it would say to its peers goes out.
        machine.inner.shutdown.cancel();
        machine.inner.engine.shutdown();
        let again = start(&coord, &identity).await;
        assert_eq!(again.node_key(), key);
        let restarted = Instant::now();
        while !echoed(&client, &key).await {
            assert!(
                restarted.elapsed() < Duration::from_secs(60),
                "still on the connection of the machine that died"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        client.shutdown();
        again.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_forward_holds_a_bounded_number_of_udp_flows() {
        let (_coord, machine, client, info) = pair().await;
        let forward = client.forward(info.node_key, "echo", None).await.unwrap();
        let before = client.inner.engine.vnet.bound();
        let mut sources = Vec::new();
        for _ in 0..150 {
            let s = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            s.send_to(b"hi", forward.local).await.unwrap();
            sources.push(s);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        // Every datagram read, and the ended flows' ports free again.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let flows = client.inner.engine.vnet.bound() - before;
        assert!((1..=64).contains(&flows), "{flows} flows");
        drop(forward);
        client.shutdown();
        machine.shutdown();
    }
}
