// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The data plane: WireGuard sessions per peer over one UDP socket pair,
//! path discovery (direct first, hole punching, encrypted relay fallback)
//! and the virtual network the decrypted packets land on.
//!
//! - Every peer has a boringtun [`Tunn`] (the WireGuard protocol state
//!   machine; this crate never touches a TUN device or the kernel).
//! - A packet to a peer goes to its best direct path when one answered a
//!   disco ping recently, else through the coordinator's relay, which only
//!   ever sees WireGuard or disco ciphertext.
//! - Discovery pings every candidate endpoint of an active peer and asks
//!   the peer (through the relay) to ping back at the same time, which opens
//!   both NATs. The lowest-latency answering path wins; a path that stops
//!   answering falls back to the relay within [`TRUST`].

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use boringtun::noise::handshake::parse_handshake_anon;
use boringtun::noise::rate_limiter::RateLimiter;
use boringtun::noise::{Packet, Tunn, TunnResult};
use tokio::net::UdpSocket;
use tokio::sync::{Notify, mpsc, oneshot};

use crate::disco::{self, Message, Sealer};
use crate::key::{NodeIdentity, PublicKey};
use crate::proto::PeerInfo;
use crate::stun;
use crate::vnet::{Outbound, VNet, Writable};

/// How long a direct path stays in use after its last pong.
pub const TRUST: Duration = Duration::from_millis(6500);
/// How often an active peer's paths are re-pinged.
pub const PING_INTERVAL: Duration = Duration::from_millis(2500);
/// How often call-me-maybe goes out while no direct path works.
const CMM_INTERVAL: Duration = Duration::from_secs(5);
/// A peer is active while traffic flowed within this window.
const ACTIVE: Duration = Duration::from_secs(45);
/// How long traffic stays off a relay that said it forwards nothing. The next
/// packet after that asks it again, and it repeats itself if it still does
/// not; longer than it waits between two such notices.
const RELAY_HOLD: Duration = Duration::from_secs(45);
/// Largest datagram handled.
const MAX_DATAGRAM: usize = 65_535;

/// The path a packet takes to a peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Path {
    /// Straight to this UDP endpoint.
    Direct(SocketAddr),
    /// Through the coordinator's relay.
    Relay,
}

impl std::fmt::Display for Path {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Path::Direct(a) => write!(f, "direct {a}"),
            Path::Relay => f.write_str("relay"),
        }
    }
}

/// Which path traffic to a peer should take (`cua mesh status --prefer`,
/// `CUA_MESH_PREFER`).
///
/// - `auto` (the default): the fastest answering direct path (the local
///   network or across the internet), the relay while none answers;
/// - `lan`: a path on the local network whenever one answers, even when a
///   path across the internet is faster; otherwise as `auto`;
/// - `direct`: as `auto` (direct first, the relay only while no direct path
///   answers), named so a pin reads plainly;
/// - `relay`: the relay always (end-to-end encrypted all the same).
///
/// Whatever the pin, traffic never stops: a pinned path that goes away
/// falls back to the next one, and comes back when it answers again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Prefer {
    /// Fastest first.
    #[default]
    Auto,
    /// The local network first.
    Lan,
    /// Direct first.
    Direct,
    /// The relay only.
    Relay,
}

impl Prefer {
    /// The environment variable that sets the pin at start.
    pub const ENV: &'static str = "CUA_MESH_PREFER";

    /// Its word.
    pub fn as_str(self) -> &'static str {
        match self {
            Prefer::Auto => "auto",
            Prefer::Lan => "lan",
            Prefer::Direct => "direct",
            Prefer::Relay => "relay",
        }
    }

    /// Parses its word.
    pub fn parse(word: &str) -> Option<Prefer> {
        match word.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Some(Prefer::Auto),
            "lan" | "local" => Some(Prefer::Lan),
            "direct" => Some(Prefer::Direct),
            "relay" => Some(Prefer::Relay),
            _ => None,
        }
    }

    /// `CUA_MESH_PREFER`, else auto.
    pub fn from_env() -> Prefer {
        std::env::var(Self::ENV)
            .ok()
            .and_then(|v| Prefer::parse(&v))
            .unwrap_or_default()
    }

    fn to_u8(self) -> u8 {
        self as u8
    }

    fn from_u8(v: u8) -> Prefer {
        match v {
            1 => Prefer::Lan,
            2 => Prefer::Direct,
            3 => Prefer::Relay,
            _ => Prefer::Auto,
        }
    }
}

/// An endpoint on the local network: a private, link-local or unique-local
/// address (the two machines see each other without the internet).
pub fn is_lan(addr: &SocketAddr) -> bool {
    match addr.ip() {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            let s = v6.segments()[0];
            (s & 0xfe00) == 0xfc00 || (s & 0xffc0) == 0xfe80
        }
    }
}

/// Whether a pong from `new` (round trip `rtt`) should replace the current
/// best direct path `best` (round trip `brtt`), given the pin. `stale`: the
/// current path missed its last round or a ping went unanswered.
pub(crate) fn should_switch(
    prefer: Prefer,
    best: SocketAddr,
    brtt: Duration,
    new: SocketAddr,
    rtt: Duration,
    stale: bool,
) -> bool {
    if stale {
        return true;
    }
    if prefer == Prefer::Lan {
        match (is_lan(&best), is_lan(&new)) {
            (false, true) => return true,
            (true, false) => return false,
            _ => {}
        }
    }
    rtt.as_secs_f64() < brtt.as_secs_f64() * 0.8
}

#[derive(Debug, Default)]
struct Candidate {
    last_ping: Option<Instant>,
    last_pong: Option<Instant>,
    rtt: Option<Duration>,
    /// From the peer's own endpoint list (kept across netmaps).
    advertised: bool,
}

#[derive(Debug, Default)]
struct PathState {
    candidates: HashMap<SocketAddr, Candidate>,
    pending: HashMap<disco::TxId, (SocketAddr, Instant)>,
    best: Option<(SocketAddr, Duration, Instant)>,
    last_round: Option<Instant>,
    last_cmm: Option<Instant>,
    switches: u64,
}

/// Endpoints kept per peer. A peer names its own (the map, call-me-maybe,
/// every address it pings from), so the list is bounded.
const MAX_CANDIDATES: usize = 64;

/// How long a ping waits for its pong.
const PING_EXPIRY: Duration = Duration::from_secs(10);
/// Unanswered pings to one peer's endpoints past which it gets no more by
/// asking. It names the endpoints and says when to ping them (a ping, a
/// call-me-maybe), so without a limit it could aim this node's pings at
/// anyone, at any rate. Discovery paces itself and does not stop here.
const MAX_PENDING: usize = 256;

impl PathState {
    /// Forgets the pings no pong will come for.
    fn expire_pending(&mut self, now: Instant) {
        self.pending
            .retain(|_, (_, at)| now.duration_since(*at) < PING_EXPIRY);
    }

    /// The candidate `addr`, added when new. At the limit the least useful
    /// one goes: never the path in use, and those that answered last.
    fn learn(&mut self, addr: SocketAddr) -> &mut Candidate {
        if !self.candidates.contains_key(&addr) && self.candidates.len() >= MAX_CANDIDATES {
            let best = self.best.map(|b| b.0);
            let evict = self
                .candidates
                .iter()
                .filter(|(a, _)| Some(**a) != best)
                .min_by_key(|(_, c)| (c.last_pong, c.advertised, c.last_ping))
                .map(|(a, _)| *a);
            if let Some(a) = evict {
                self.candidates.remove(&a);
            }
        }
        self.candidates.entry(addr).or_default()
    }

    /// Every candidate, the longest unprobed first, so a long list is worked
    /// through round by round.
    fn by_last_ping(&self) -> Vec<SocketAddr> {
        let mut all: Vec<_> = self
            .candidates
            .iter()
            .map(|(a, c)| (c.last_ping, *a))
            .collect();
        all.sort_by_key(|(at, _)| *at);
        all.into_iter().map(|(_, a)| a).collect()
    }

    fn current(&self, now: Instant) -> Path {
        match self.best {
            Some((addr, _, at)) if now.duration_since(at) < TRUST => Path::Direct(addr),
            _ => Path::Relay,
        }
    }
}

/// Per-peer counters.
#[derive(Debug, Default)]
pub struct PeerCounters {
    /// Encrypted bytes sent directly.
    pub tx_direct: AtomicU64,
    /// Encrypted bytes sent through the relay.
    pub tx_relay: AtomicU64,
    /// Encrypted bytes received directly.
    pub rx_direct: AtomicU64,
    /// Encrypted bytes received through the relay.
    pub rx_relay: AtomicU64,
}

pub(crate) struct Peer {
    pub(crate) info: RwLock<PeerInfo>,
    index: u32,
    tunn: Mutex<Tunn>,
    sealer: Sealer,
    path: Mutex<PathState>,
    /// When traffic last flowed (never, if it did not).
    last_activity: Mutex<Option<Instant>>,
    pub(crate) counters: PeerCounters,
}

impl Peer {
    pub(crate) fn key(&self) -> PublicKey {
        self.info.read().expect("info").node_key
    }

    pub(crate) fn path(&self) -> Path {
        self.path.lock().expect("path").current(Instant::now())
    }

    pub(crate) fn rtt(&self) -> Option<Duration> {
        let p = self.path.lock().expect("path");
        match p.current(Instant::now()) {
            Path::Direct(_) => p.best.map(|b| b.1),
            Path::Relay => None,
        }
    }

    pub(crate) fn path_switches(&self) -> u64 {
        self.path.lock().expect("path").switches
    }

    pub(crate) fn handshake_age(&self) -> Option<Duration> {
        self.tunn.lock().expect("tunn").time_since_last_handshake()
    }

    fn touch(&self) {
        *self.last_activity.lock().expect("activity") = Some(Instant::now());
    }

    fn active(&self, now: Instant) -> bool {
        self.last_activity
            .lock()
            .expect("activity")
            .is_some_and(|at| now.duration_since(at) < ACTIVE)
    }
}

#[derive(Default)]
struct PeerTable {
    by_key: HashMap<PublicKey, Arc<Peer>>,
    by_addr: HashMap<Ipv6Addr, Arc<Peer>>,
    /// More than one peer may name the same disco key: only the node key is
    /// proven to the coordinator, so a peer can claim another's.
    by_disco: HashMap<PublicKey, Vec<Arc<Peer>>>,
    by_index: HashMap<u32, Arc<Peer>>,
}

struct Sockets {
    v4: Arc<UdpSocket>,
    v6: Option<Arc<UdpSocket>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

/// Outgoing relay packets: `(destination node key, packet)`.
pub(crate) type RelayTx = mpsc::Sender<(PublicKey, Vec<u8>)>;

/// The data plane.
pub(crate) struct Engine {
    identity: NodeIdentity,
    me: PublicKey,
    /// Checks a handshake's first MAC, and never limits (each [`Tunn`] has
    /// its own limit).
    handshake_mac: RateLimiter,
    pub(crate) vnet: Arc<VNet>,
    peers: RwLock<PeerTable>,
    sockets: RwLock<Option<Sockets>>,
    listen_port: u16,
    relay_tx: Mutex<Option<RelayTx>>,
    next_index: AtomicU32,
    stun_waiters: Mutex<HashMap<stun::TxId, oneshot::Sender<SocketAddr>>>,
    local_endpoints: RwLock<Vec<SocketAddr>>,
    disco_kick: Notify,
    /// Never use direct paths (tests and `CUA_MESH_RELAY_ONLY`).
    relay_only: AtomicBool,
    /// The relay said that it forwards nothing: no traffic goes to it until
    /// then. See [`Self::hold_relay`].
    relay_held: Mutex<Option<Instant>>,
    /// [`Prefer`], as its `u8`.
    prefer: AtomicU8,
    /// Whether the local network may be used at all (default). Off for a node
    /// whose network refuses it (a Space on the internet-only default): it
    /// then never pings, answers on or advertises a local address, so the
    /// refusing network sees nothing to refuse.
    lan_allowed: AtomicBool,
    peers_changed: tokio::sync::watch::Sender<u64>,
}

impl Engine {
    pub(crate) async fn new(
        identity: NodeIdentity,
        listen_port: u16,
        relay_only: bool,
    ) -> io::Result<Arc<Self>> {
        let me = identity.public();
        let vnet = VNet::new(identity.addr());
        let (peers_changed, _) = tokio::sync::watch::channel(0);
        let engine = Arc::new(Self {
            identity,
            me,
            handshake_mac: RateLimiter::new(&me.x25519(), u64::MAX),
            vnet,
            peers: RwLock::new(PeerTable::default()),
            sockets: RwLock::new(None),
            listen_port,
            relay_tx: Mutex::new(None),
            next_index: AtomicU32::new(rand::random::<u32>() & 0x00ff_ffff),
            stun_waiters: Mutex::new(HashMap::new()),
            local_endpoints: RwLock::new(Vec::new()),
            disco_kick: Notify::new(),
            relay_only: AtomicBool::new(relay_only),
            relay_held: Mutex::new(None),
            prefer: AtomicU8::new(Prefer::Auto.to_u8()),
            lan_allowed: AtomicBool::new(true),
            peers_changed,
        });
        let out: Arc<dyn Outbound> = engine.clone();
        engine.vnet.set_outbound(Arc::downgrade(&out));
        // `out` is the engine itself; the Weak keeps working as long as the
        // engine lives.
        drop(out);
        engine.bind(listen_port).await?;
        let weak = Arc::downgrade(&engine);
        tokio::spawn(async move { maintenance(weak).await });
        Ok(engine)
    }

    /// (Re)binds the UDP sockets: `port` 0 picks a fresh one.
    pub(crate) async fn bind(self: &Arc<Self>, port: u16) -> io::Result<()> {
        let v4 = bind_udp(SocketAddr::from(([0, 0, 0, 0], port)))?;
        // IPv6 asks for the same `port`, so an ephemeral request stays
        // ephemeral: never the explicit port number IPv4 was given. Binding
        // every address to an explicit UDP port is what makes Windows
        // Firewall stop and ask the user to allow the app ("Do you want to
        // allow public and private networks to access this app?"), which it
        // did for `cua` and `cua-spacesd` (CUA-3515); an ephemeral bind never
        // asks. Direct paths need no inbound rule: both peers send first, and
        // the firewall lets each one's answers in. The two sockets need not
        // share a port: each one's is advertised (`local_ports`, STUN).
        let v6 = bind_udp(SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)))
            .or_else(|_| bind_udp(SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))))
            .ok();
        let mut tasks = Vec::new();
        for sock in std::iter::once(v4.clone()).chain(v6.clone()) {
            let weak = Arc::downgrade(self);
            tasks.push(tokio::spawn(async move { recv_loop(weak, sock).await }));
        }
        let old = self
            .sockets
            .write()
            .expect("sockets")
            .replace(Sockets { v4, v6, tasks });
        if let Some(old) = old {
            for t in old.tasks {
                t.abort();
            }
        }
        Ok(())
    }

    /// Moves to fresh UDP ports (a network change: new NAT mappings) and
    /// forgets every direct path, so traffic stays on the relay until
    /// discovery finds the new ones.
    pub(crate) async fn rebind(self: &Arc<Self>) -> io::Result<()> {
        self.bind(0).await?;
        self.forget_paths();
        Ok(())
    }

    /// Forgets every direct path (the network changed under us).
    pub(crate) fn forget_paths(&self) {
        for p in self.peers.read().expect("peers").by_key.values() {
            let mut path = p.path.lock().expect("path");
            path.best = None;
            path.last_round = None;
            path.last_cmm = None;
            path.pending.clear();
        }
        self.disco_kick.notify_one();
    }

    pub(crate) fn local_ports(&self) -> (u16, Option<u16>) {
        let s = self.sockets.read().expect("sockets");
        // Shut down (the discovery loop may run once more): no sockets.
        let Some(s) = s.as_ref() else {
            return (self.listen_port, None);
        };
        (
            s.v4.local_addr()
                .map(|a| a.port())
                .unwrap_or(self.listen_port),
            s.v6.as_ref()
                .and_then(|v| v.local_addr().ok())
                .map(|a| a.port()),
        )
    }

    pub(crate) fn set_relay(&self, tx: Option<RelayTx>) {
        *self.relay_tx.lock().expect("relay") = tx;
    }

    #[cfg(test)]
    pub(crate) fn relay_sender(&self) -> Option<RelayTx> {
        self.relay_tx.lock().expect("relay").clone()
    }

    pub(crate) fn set_relay_only(&self, on: bool) {
        self.relay_only.store(on, Ordering::SeqCst);
        if on {
            self.forget_paths();
        }
    }

    /// The path pin ([`Prefer`]).
    pub(crate) fn prefer(&self) -> Prefer {
        Prefer::from_u8(self.prefer.load(Ordering::Relaxed))
    }

    /// Pins the path: `relay` keeps traffic on the relay; leaving it lets
    /// discovery find direct paths again; any change re-selects at once.
    pub(crate) fn set_prefer(&self, prefer: Prefer) {
        let was = self.prefer();
        self.prefer.store(prefer.to_u8(), Ordering::SeqCst);
        if prefer == Prefer::Relay {
            self.set_relay_only(true);
        } else if was == Prefer::Relay {
            self.relay_only.store(false, Ordering::SeqCst);
        }
        self.forget_paths();
    }

    /// Allows or forbids paths on the local network. Forbidding drops what
    /// was learned on it (a best path included) and stops advertising local
    /// addresses; paths across the internet and the relay are untouched.
    pub(crate) fn set_lan_allowed(&self, on: bool) {
        self.lan_allowed.store(on, Ordering::SeqCst);
        if !on {
            for p in self.peers() {
                let mut ps = p.path.lock().expect("path");
                ps.candidates.retain(|a, _| !is_lan(a));
                ps.pending.retain(|_, (a, _)| !is_lan(a));
                if ps.best.is_some_and(|(a, _, _)| is_lan(&a)) {
                    ps.best = None;
                }
            }
            let kept: Vec<SocketAddr> = self
                .local_endpoints
                .read()
                .expect("endpoints")
                .iter()
                .copied()
                .filter(|a| !is_lan(a))
                .collect();
            self.set_local_endpoints(kept);
        }
    }

    /// Whether `addr` may be sent to or pinged: not a local-network address
    /// while the local network is forbidden ([`Self::set_lan_allowed`]).
    pub(crate) fn may_use(&self, addr: &SocketAddr) -> bool {
        self.lan_allowed.load(Ordering::Relaxed) || !is_lan(addr)
    }

    /// Whether traffic is kept on the relay (a pin or
    /// `CUA_MESH_RELAY_ONLY`). Not while the relay forwards nothing: a pinned
    /// path that goes away falls back to the next one ([`Prefer`]).
    pub(crate) fn relay_only(&self) -> bool {
        self.relay_only.load(Ordering::Relaxed) && !self.relay_held()
    }

    /// The relay forwards nothing for now: keeps traffic off it for
    /// [`RELAY_HOLD`] and looks for direct paths at once. Discovery packets
    /// still go through it.
    pub(crate) fn hold_relay(&self) {
        let held = self
            .relay_held
            .lock()
            .expect("relay held")
            .replace(Instant::now() + RELAY_HOLD);
        if held.is_none() {
            self.disco_kick.notify_one();
        }
    }

    /// Ends the hold: what a relay said before this connection to it is not
    /// what it says now (it may have been restarted with another limit). One
    /// that still forwards nothing says so again at once.
    pub(crate) fn release_relay(&self) {
        *self.relay_held.lock().expect("relay held") = None;
    }

    /// Whether the relay said lately that it forwards nothing.
    pub(crate) fn relay_held(&self) -> bool {
        let mut held = self.relay_held.lock().expect("relay held");
        if held.is_some_and(|until| Instant::now() >= until) {
            *held = None;
        }
        held.is_some()
    }

    pub(crate) fn set_local_endpoints(&self, mut endpoints: Vec<SocketAddr>) {
        endpoints.retain(|a| self.may_use(a));
        let changed = {
            let mut eps = self.local_endpoints.write().expect("endpoints");
            let changed = *eps != endpoints;
            *eps = endpoints;
            changed
        };
        if changed {
            // Peers still on the relay hear about the new endpoints now,
            // not at the next round.
            for p in self.peers.read().expect("peers").by_key.values() {
                let mut ps = p.path.lock().expect("path");
                if ps.current(Instant::now()) == Path::Relay {
                    ps.last_round = None;
                    ps.last_cmm = None;
                }
            }
            self.disco_kick.notify_one();
        }
    }

    pub(crate) fn subscribe_peers(&self) -> tokio::sync::watch::Receiver<u64> {
        self.peers_changed.subscribe()
    }

    /// Replaces the peer set. Peers whose keys are unchanged keep their
    /// WireGuard sessions and paths.
    pub(crate) fn set_peers(&self, infos: Vec<PeerInfo>) {
        let mut table = self.peers.write().expect("peers");
        let mut next = PeerTable::default();
        for info in infos {
            if info.node_key == self.me || info.addr() == self.vnet_addr() {
                continue;
            }
            let peer = match table.by_key.get(&info.node_key) {
                Some(existing)
                    if existing.info.read().expect("info").disco_key == info.disco_key =>
                {
                    {
                        let mut path = existing.path.lock().expect("path");
                        // Keep learned candidates; refresh advertised ones.
                        path.candidates
                            .retain(|_, c| !c.advertised || c.last_pong.is_some());
                        for e in info.endpoints.iter().filter(|e| self.may_use(e)) {
                            path.learn(*e).advertised = true;
                        }
                    }
                    *existing.info.write().expect("info") = info.clone();
                    existing.clone()
                }
                _ => Arc::new(self.new_peer(info.clone())),
            };
            next.by_addr.insert(info.addr(), peer.clone());
            next.by_disco
                .entry(info.disco_key)
                .or_default()
                .push(peer.clone());
            next.by_index.insert(peer.index, peer.clone());
            next.by_key.insert(info.node_key, peer);
        }
        *table = next;
        drop(table);
        self.peers_changed.send_modify(|v| *v += 1);
        self.disco_kick.notify_one();
    }

    fn vnet_addr(&self) -> Ipv6Addr {
        self.identity.addr()
    }

    fn new_peer(&self, info: PeerInfo) -> Peer {
        let index = self.next_index.fetch_add(1, Ordering::Relaxed) & 0x00ff_ffff;
        let tunn = Tunn::new(
            self.identity.node.x25519(),
            info.node_key.x25519(),
            None,
            None,
            index,
            None,
        );
        let sealer = Sealer::new(&self.identity.disco, &info.disco_key);
        let mut path = PathState::default();
        for e in info.endpoints.iter().filter(|e| self.may_use(e)) {
            path.learn(*e).advertised = true;
        }
        Peer {
            info: RwLock::new(info),
            index,
            tunn: Mutex::new(tunn),
            sealer,
            path: Mutex::new(path),
            last_activity: Mutex::new(None),
            counters: PeerCounters::default(),
        }
    }

    /// Drops one peer now (a revoked pairing), before the next map.
    pub(crate) fn remove_peer(&self, key: &PublicKey) {
        let mut table = self.peers.write().expect("peers");
        if let Some(p) = table.by_key.remove(key) {
            let info = p.info.read().expect("info").clone();
            table.by_addr.remove(&info.addr());
            if let Some(same) = table.by_disco.get_mut(&info.disco_key) {
                same.retain(|o| !Arc::ptr_eq(o, &p));
                if same.is_empty() {
                    table.by_disco.remove(&info.disco_key);
                }
            }
            table.by_index.remove(&p.index);
        }
        drop(table);
        self.peers_changed.send_modify(|v| *v += 1);
    }

    pub(crate) fn peer(&self, key: &PublicKey) -> Option<Arc<Peer>> {
        self.peers.read().expect("peers").by_key.get(key).cloned()
    }

    pub(crate) fn peer_by_addr(&self, addr: &Ipv6Addr) -> Option<Arc<Peer>> {
        self.peers.read().expect("peers").by_addr.get(addr).cloned()
    }

    pub(crate) fn peers(&self) -> Vec<Arc<Peer>> {
        self.peers
            .read()
            .expect("peers")
            .by_key
            .values()
            .cloned()
            .collect()
    }

    /// Marks `key` as about to be used, so discovery starts now.
    pub(crate) fn want(&self, key: &PublicKey) {
        if let Some(p) = self.peer(key) {
            p.touch();
            self.disco_kick.notify_one();
        }
    }

    // ---- sending ----

    fn send_udp(&self, dst: SocketAddr, data: &[u8]) -> io::Result<()> {
        // The one place a datagram leaves: nothing goes to a local address
        // while the network refuses them (not even a reply to a ping).
        if !self.may_use(&dst) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the local network is off for this node",
            ));
        }
        let s = self.sockets.read().expect("sockets");
        let s = s
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "unbound"))?;
        let sock = match dst {
            SocketAddr::V4(_) => &s.v4,
            SocketAddr::V6(_) => {
                s.v6.as_ref()
                    .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "no IPv6 socket"))?
            }
        };
        sock.try_send_to(data, dst).map(|_| ())
    }

    fn send_relay(&self, dst: PublicKey, data: &[u8]) -> io::Result<()> {
        let tx = self.relay_tx.lock().expect("relay").clone();
        match tx {
            // Not `WouldBlock`: that is a full socket, which QUIC waits out
            // by polling the sockets, and they say nothing about this queue.
            Some(tx) => tx
                .try_send((dst, data.to_vec()))
                .map_err(|_| io::Error::other("relay queue full")),
            None => Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "relay unavailable",
            )),
        }
    }

    fn send_via(&self, peer: &Peer, path: Path, data: &[u8]) -> io::Result<()> {
        match path {
            Path::Direct(addr) => {
                peer.counters
                    .tx_direct
                    .fetch_add(data.len() as u64, Ordering::Relaxed);
                self.send_udp(addr, data)
            }
            // Lost like any packet on a path that is gone: the sessions wait
            // for a direct path instead of filling a relay that drops them.
            Path::Relay if self.relay_held() => Ok(()),
            Path::Relay => {
                peer.counters
                    .tx_relay
                    .fetch_add(data.len() as u64, Ordering::Relaxed);
                self.send_relay(peer.key(), data)
            }
        }
    }

    fn send_to_peer(&self, peer: &Peer, data: &[u8]) -> io::Result<()> {
        let path = if self.relay_only() {
            Path::Relay
        } else {
            peer.path()
        };
        let r = self.send_via(peer, path, data);
        if matches!(&r, Err(e) if e.kind() != io::ErrorKind::WouldBlock) && path != Path::Relay {
            // A direct send failing outright (no route after a network
            // change): fall back to the relay for this packet.
            return self.send_via(peer, Path::Relay, data);
        }
        r
    }

    fn drain(&self, peer: &Peer, path: Path, tunn: &mut Tunn, buf: &mut [u8]) {
        while let TunnResult::WriteToNetwork(p) = tunn.decapsulate(None, &[], buf) {
            let _ = self.send_via(peer, path, p);
        }
    }

    // ---- receiving ----

    fn on_datagram(&self, path: Path, relay_src: Option<PublicKey>, data: &[u8]) {
        if matches!(path, Path::Direct(_)) && stun::is_stun(data) {
            if let Some((tx, mapped)) = stun::parse_response(data)
                && let Some(w) = self.stun_waiters.lock().expect("stun").remove(&tx)
            {
                let _ = w.send(mapped);
            }
            return;
        }
        if disco::is_disco(data) {
            self.on_disco(path, relay_src, data);
            return;
        }
        self.on_wireguard(path, relay_src, data);
    }

    /// Who a handshake says it is from. Anyone can send one here, and
    /// reading the name costs a key agreement, so the MAC that proves the
    /// sender knows this node's key (a hash) is checked first.
    fn handshake_sender(&self, data: &[u8]) -> Option<PublicKey> {
        let Ok(Packet::HandshakeInit(init)) = self.handshake_mac.verify_packet(None, data, &mut [])
        else {
            return None;
        };
        parse_handshake_anon(&self.identity.node.x25519(), &self.me.x25519(), &init)
            .ok()
            .map(|half| PublicKey(half.peer_static_public))
    }

    fn on_wireguard(&self, path: Path, relay_src: Option<PublicKey>, data: &[u8]) {
        let by_index = |receiver: u32| {
            let table = self.peers.read().expect("peers");
            table.by_index.get(&(receiver >> 8)).cloned()
        };
        let peer = match Tunn::parse_incoming_packet(data) {
            Ok(Packet::HandshakeInit(_)) => {
                self.handshake_sender(data).and_then(|key| self.peer(&key))
            }
            Ok(Packet::HandshakeResponse(r)) => by_index(r.receiver_idx),
            Ok(Packet::PacketCookieReply(c)) => by_index(c.receiver_idx),
            Ok(Packet::PacketData(d)) => by_index(d.receiver_idx),
            Err(_) => None,
        };
        let Some(peer) = peer else {
            return;
        };
        if let Some(src) = relay_src
            && src != peer.key()
        {
            // A relayed packet must come from the peer it names.
            return;
        }
        match path {
            Path::Direct(_) => peer
                .counters
                .rx_direct
                .fetch_add(data.len() as u64, Ordering::Relaxed),
            Path::Relay => peer
                .counters
                .rx_relay
                .fetch_add(data.len() as u64, Ordering::Relaxed),
        };
        let src_ip = match path {
            Path::Direct(a) => Some(a.ip()),
            Path::Relay => None,
        };
        // Decryption never grows a packet; queued packets flushed after a
        // handshake are at most one tunnel MTU plus overhead.
        let mut buf = vec![0u8; (data.len() + 64).max(2048)];
        let mut tunn = peer.tunn.lock().expect("tunn");
        let authentic = match tunn.decapsulate(src_ip, data, &mut buf) {
            TunnResult::WriteToNetwork(p) => {
                // A cookie reply answers a handshake that was not looked at.
                let authentic = !matches!(
                    Tunn::parse_incoming_packet(p),
                    Ok(Packet::PacketCookieReply(_))
                );
                let _ = self.send_via(&peer, path, p);
                self.drain(&peer, path, &mut tunn, &mut buf);
                authentic
            }
            TunnResult::WriteToTunnelV6(p, src) => {
                // Cryptokey routing: the inner source must be the peer's
                // own address.
                if src == peer.info.read().expect("info").addr() {
                    peer.touch();
                    self.vnet.deliver(p);
                }
                true
            }
            TunnResult::WriteToTunnelV4(..) | TunnResult::Done => true,
            TunnResult::Err(_) => false,
        };
        drop(tunn);
        if let Path::Direct(addr) = path
            && authentic
        {
            // Traffic the peer sent from an endpoint: worth probing. Anyone
            // can send the rest, from any address.
            let mut ps = peer.path.lock().expect("path");
            if ps.best.is_none() && !ps.candidates.contains_key(&addr) && self.may_use(&addr) {
                ps.learn(addr);
                drop(ps);
                self.disco_kick.notify_one();
            }
        }
    }

    fn on_disco(&self, path: Path, relay_src: Option<PublicKey>, data: &[u8]) {
        let Some(sender) = disco::sender(data) else {
            return;
        };
        let mut named = self
            .peers
            .read()
            .expect("peers")
            .by_disco
            .get(&sender)
            .cloned()
            .unwrap_or_default();
        if let Some(src) = relay_src {
            named.retain(|p| p.key() == src);
        }
        // One disco key, so one sealer opens it for all of them.
        let Some(msg) = named.first().and_then(|p| p.sealer.open(data)) else {
            return;
        };
        // Whose it is: a ping says, a pong answers a ping of ours.
        match &msg {
            Message::Ping { node, .. } => named.retain(|p| p.key() == *node),
            Message::Pong { tx, .. } => {
                named.retain(|p| p.path.lock().expect("path").pending.contains_key(tx));
            }
            Message::CallMeMaybe { .. } => {}
        }
        let [peer] = named.as_slice() else {
            return;
        };
        let now = Instant::now();
        match msg {
            Message::Ping { tx, .. } => {
                let observed = match path {
                    Path::Direct(a) => a,
                    Path::Relay => SocketAddr::from(([0, 0, 0, 0], 0)),
                };
                let pong = peer.sealer.seal(&Message::Pong { tx, src: observed });
                let _ = match path {
                    Path::Direct(a) => self.send_udp(a, &pong),
                    Path::Relay => self.send_relay(peer.key(), &pong),
                };
                if let Path::Direct(a) = path
                    && !self.relay_only()
                    && self.may_use(&a)
                {
                    let mut ps = peer.path.lock().expect("path");
                    let fresh = !ps.candidates.contains_key(&a);
                    let unconfirmed = ps.learn(a).last_pong.is_none();
                    drop(ps);
                    if fresh || unconfirmed {
                        // Ping back right away: a ping that got through
                        // means our ping back likely gets through too.
                        self.ping_asked(peer, a);
                        // The peer may have moved: check the current path
                        // too, so a silent one is noticed within a round
                        // trip or two (see `reselect`).
                        let best = peer.path.lock().expect("path").best.map(|b| b.0);
                        if let Some(best) = best
                            && best != a
                        {
                            self.ping_asked(peer, best);
                        }
                    }
                }
            }
            Message::Pong { tx, src } => {
                let mut ps = peer.path.lock().expect("path");
                let Some((addr, sent)) = ps.pending.remove(&tx) else {
                    return;
                };
                if path != Path::Direct(addr) {
                    return;
                }
                let rtt = now.duration_since(sent);
                let c = ps.learn(addr);
                c.last_pong = Some(now);
                c.rtt = Some(rtt);
                let switch = match ps.best {
                    None => true,
                    Some((b, _, at)) if b == addr => {
                        ps.best = Some((addr, rtt, now));
                        let _ = at;
                        false
                    }
                    Some((best, brtt, at)) => {
                        // The current path leaves a ping unanswered well past
                        // its round trip (the peer moved: a new NAT mapping
                        // or network), it missed its last ping round, or
                        // this one is clearly faster (or on the local
                        // network, when pinned to it).
                        let overdue = brtt * 2 + Duration::from_millis(100);
                        let best_silent = ps.pending.values().any(|(a, t)| {
                            *a == best && *t > at && now.duration_since(*t) > overdue
                        });
                        let stale = best_silent
                            || now.duration_since(at) > PING_INTERVAL + Duration::from_secs(1);
                        should_switch(self.prefer(), best, brtt, addr, rtt, stale)
                    }
                };
                if switch {
                    ps.best = Some((addr, rtt, now));
                    ps.switches += 1;
                    tracing::debug!(peer = %peer.key().short(), %addr, ?rtt, "direct path");
                }
                drop(ps);
                if !src.ip().is_unspecified() {
                    let mut eps = self.local_endpoints.write().expect("endpoints");
                    if !eps.contains(&src) && eps.len() < 32 && self.may_use(&src) {
                        // Peer-reflexive: how the peer sees us.
                        eps.push(src);
                    }
                }
            }
            Message::CallMeMaybe { endpoints } => {
                if self.relay_only() {
                    return;
                }
                // Ping what it sent and what the map says, all at once: the
                // peer is pinging us right now, so both NATs open.
                let targets: Vec<SocketAddr> = {
                    let mut ps = peer.path.lock().expect("path");
                    let mut named: Vec<SocketAddr> =
                        endpoints.into_iter().filter(|e| self.may_use(e)).collect();
                    for e in &named {
                        ps.learn(*e);
                    }
                    let rest = ps.by_last_ping();
                    named.extend(
                        rest.into_iter()
                            .filter(|a| !named.contains(a))
                            .collect::<Vec<_>>(),
                    );
                    named
                };
                peer.touch();
                for e in targets.into_iter().take(32) {
                    if e.port() != 0 && !e.ip().is_unspecified() {
                        self.ping_asked(peer, e);
                    }
                }
            }
        }
    }

    /// A ping the peer asked for, within [`MAX_PENDING`].
    fn ping_asked(&self, peer: &Peer, addr: SocketAddr) {
        {
            let mut ps = peer.path.lock().expect("path");
            ps.expire_pending(Instant::now());
            if ps.pending.len() >= MAX_PENDING {
                return;
            }
        }
        self.ping(peer, addr);
    }

    fn ping(&self, peer: &Peer, addr: SocketAddr) {
        if !self.may_use(&addr) {
            return;
        }
        let tx: disco::TxId = rand::random();
        {
            let mut ps = peer.path.lock().expect("path");
            let now = Instant::now();
            ps.expire_pending(now);
            ps.pending.insert(tx, (addr, now));
            ps.learn(addr).last_ping = Some(now);
        }
        let msg = peer.sealer.seal(&Message::Ping { tx, node: self.me });
        let _ = self.send_udp(addr, &msg);
    }

    /// One discovery round for every active peer.
    fn discover(&self) {
        if self.relay_only() {
            return;
        }
        let now = Instant::now();
        let endpoints = self.local_endpoints.read().expect("endpoints").clone();
        for peer in self.peers() {
            if !peer.active(now) {
                continue;
            }
            let (targets, send_cmm) = {
                let mut ps = peer.path.lock().expect("path");
                let fresh_best =
                    matches!(ps.best, Some((_, _, at)) if now.duration_since(at) < PING_INTERVAL);
                let due = ps
                    .last_round
                    .is_none_or(|t| now.duration_since(t) >= PING_INTERVAL);
                if fresh_best || !due {
                    continue;
                }
                ps.last_round = Some(now);
                let trusted = matches!(ps.current(now), Path::Direct(_));
                let targets: Vec<SocketAddr> = match (trusted, ps.best) {
                    // Keep the working path alive; re-probe the others
                    // less often.
                    (true, Some((b, _, _))) => std::iter::once(b)
                        .chain(ps.by_last_ping().into_iter().filter(|a| {
                            *a != b
                                && ps.candidates[a]
                                    .last_ping
                                    .is_none_or(|t| now.duration_since(t) > Duration::from_secs(20))
                        }))
                        .collect(),
                    _ => ps.by_last_ping(),
                };
                let send_cmm = !trusted
                    && !endpoints.is_empty()
                    && ps
                        .last_cmm
                        .is_none_or(|t| now.duration_since(t) >= CMM_INTERVAL);
                if send_cmm {
                    ps.last_cmm = Some(now);
                }
                (targets, send_cmm)
            };
            if send_cmm {
                let cmm = peer.sealer.seal(&Message::CallMeMaybe {
                    endpoints: endpoints.clone(),
                });
                let _ = self.send_relay(peer.key(), &cmm);
            }
            for t in targets.into_iter().take(16) {
                if t.port() == 0 || t.ip().is_unspecified() {
                    continue;
                }
                self.ping(&peer, t);
            }
        }
    }

    /// Leaves a direct path that stopped answering for the candidate that
    /// answered most recently, without waiting for [`TRUST`] to run out.
    fn reselect(&self) {
        let now = Instant::now();
        for peer in self.peers() {
            let mut ps = peer.path.lock().expect("path");
            let Some((best, brtt, at)) = ps.best else {
                continue;
            };
            let overdue = brtt * 2 + Duration::from_millis(150);
            let silent = ps
                .pending
                .values()
                .any(|(a, t)| *a == best && *t > at && now.duration_since(*t) > overdue);
            if !silent {
                continue;
            }
            let next = ps
                .candidates
                .iter()
                .filter(|(a, c)| **a != best && c.last_pong.is_some_and(|p| p > at))
                .max_by_key(|(_, c)| c.last_pong)
                .map(|(a, c)| (*a, c.rtt.unwrap_or(brtt), c.last_pong.unwrap_or(now)));
            if let Some(next) = next {
                tracing::debug!(peer = %peer.key().short(), from = %best, to = %next.0, "direct path moved");
                ps.best = Some(next);
                ps.switches += 1;
            }
        }
    }

    fn timers(&self) {
        let mut buf = vec![0u8; 256];
        for peer in self.peers() {
            let mut tunn = peer.tunn.lock().expect("tunn");
            if let TunnResult::WriteToNetwork(p) = tunn.update_timers(&mut buf) {
                let p = p.to_vec();
                drop(tunn);
                let _ = self.send_to_peer(&peer, &p);
            }
        }
    }

    /// A packet the relay delivered from `src`.
    pub(crate) fn on_relay(&self, src: PublicKey, data: &[u8]) {
        self.on_datagram(Path::Relay, Some(src), data);
    }

    /// Asks a STUN server what our v4 socket maps to.
    pub(crate) async fn stun(&self, server: SocketAddr, timeout: Duration) -> Option<SocketAddr> {
        let tx: stun::TxId = rand::random();
        let (otx, orx) = oneshot::channel();
        self.stun_waiters.lock().expect("stun").insert(tx, otx);
        let sent = self.send_udp(server, &stun::request(tx)).is_ok();
        let got = if sent {
            tokio::time::timeout(timeout, orx)
                .await
                .ok()
                .and_then(Result::ok)
        } else {
            None
        };
        self.stun_waiters.lock().expect("stun").remove(&tx);
        got
    }

    pub(crate) fn shutdown(&self) {
        if let Some(s) = self.sockets.write().expect("sockets").take() {
            for t in s.tasks {
                t.abort();
            }
        }
        self.set_relay(None);
    }
}

impl Outbound for Engine {
    /// `Ok` unless the direct path's socket is full (`WouldBlock`, which
    /// QUIC waits out). A datagram that cannot go out otherwise (no path,
    /// the relay reconnecting or its queue full) is dropped like any lost
    /// UDP datagram and QUIC retransmits it: any other error would end the
    /// QUIC connection, and a session must outlive a relay or network blip.
    fn send_ip(&self, dst: Ipv6Addr, packet: &[u8]) -> io::Result<()> {
        let Some(peer) = self.peer_by_addr(&dst) else {
            tracing::trace!(%dst, "no mesh peer; dropping");
            return Ok(());
        };
        peer.touch();
        let mut buf = vec![0u8; packet.len() + 160];
        let out = {
            let mut tunn = peer.tunn.lock().expect("tunn");
            match tunn.encapsulate(packet, &mut buf) {
                TunnResult::WriteToNetwork(p) => Some(p.len()),
                _ => None,
            }
        };
        if let Some(n) = out
            && let Err(e) = self.send_to_peer(&peer, &buf[..n])
        {
            if e.kind() == io::ErrorKind::WouldBlock {
                return Err(e);
            }
            tracing::trace!(error = %e, "mesh send dropped");
        }
        Ok(())
    }

    /// Both sockets: a path may use either, so either may be the full one.
    /// Shut down, there is none to wait for: sends are dropped (see
    /// `send_ip`), never an error QUIC would report.
    fn writable(&self) -> Writable {
        let sockets = {
            let s = self.sockets.read().expect("sockets");
            s.as_ref().map(|s| (s.v4.clone(), s.v6.clone()))
        };
        Box::pin(async move {
            if let Some((v4, v6)) = sockets {
                v4.writable().await?;
                if let Some(v6) = v6 {
                    v6.writable().await?;
                }
            }
            Ok(())
        })
    }
}

/// The receive loops own the sockets and wait on them, not on the engine: one
/// dropped without [`Engine::shutdown`] would leave them bound for good.
impl Drop for Engine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Socket buffers: room for a window's worth of datagrams at speed, so
/// bursts are not dropped by the kernel before the receive loop runs.
const SOCKET_BUFFER: usize = 8 << 20;

fn bind_udp(addr: SocketAddr) -> io::Result<Arc<UdpSocket>> {
    use socket2::{Domain, Protocol, Socket, Type};
    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let s = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    if addr.is_ipv6() {
        // Native IPv6 only; IPv4 has its own socket.
        s.set_only_v6(true)?;
    }
    // Best effort: the kernel caps these (net.core.*mem_max on Linux).
    let _ = s.set_recv_buffer_size(SOCKET_BUFFER);
    let _ = s.set_send_buffer_size(SOCKET_BUFFER);
    s.set_nonblocking(true)?;
    s.bind(&addr.into())?;
    Ok(Arc::new(UdpSocket::from_std(s.into())?))
}

async fn recv_loop(engine: std::sync::Weak<Engine>, sock: Arc<UdpSocket>) {
    let mut buf = vec![0u8; MAX_DATAGRAM];
    loop {
        let (n, src) = match sock.recv_from(&mut buf).await {
            Ok(v) => v,
            Err(e) => {
                // ICMP-induced errors (connection refused/reset) are
                // per-datagram on some platforms; keep going.
                tracing::trace!(error = %e, "udp recv");
                tokio::time::sleep(Duration::from_millis(5)).await;
                continue;
            }
        };
        let Some(engine) = engine.upgrade() else {
            return;
        };
        let src = match src {
            SocketAddr::V6(v6) => match v6.ip().to_ipv4_mapped() {
                Some(v4) => SocketAddr::new(IpAddr::V4(v4), v6.port()),
                None => src,
            },
            v4 => v4,
        };
        engine.on_datagram(Path::Direct(src), None, &buf[..n]);
    }
}

async fn maintenance(engine: std::sync::Weak<Engine>) {
    let mut timers = tokio::time::interval(Duration::from_millis(250));
    timers.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let kick = {
            let Some(e) = engine.upgrade() else { return };
            async move { e.disco_kick.notified().await }
        };
        tokio::select! {
            _ = timers.tick() => {}
            _ = kick => {}
        }
        let Some(e) = engine.upgrade() else { return };
        if e.sockets.read().expect("sockets").is_none() {
            return;
        }
        e.timers();
        e.reselect();
        e.discover();
    }
}

#[cfg(test)]
mod prefer_tests {
    use super::*;

    fn a(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn local_network_endpoints_are_lan() {
        assert!(is_lan(&a("192.168.1.4:41641")));
        assert!(is_lan(&a("10.0.0.2:1")));
        assert!(is_lan(&a("169.254.3.3:1")));
        assert!(is_lan(&a("[fd00::1]:1")));
        assert!(is_lan(&a("[fe80::1]:1")));
        assert!(!is_lan(&a("203.0.113.9:41641")));
        assert!(!is_lan(&a("[2001:db8::1]:1")));
    }

    #[test]
    fn auto_takes_the_clearly_faster_path() {
        let ms = Duration::from_millis;
        let lan = a("192.168.1.4:1");
        let wan = a("203.0.113.9:1");
        assert!(should_switch(Prefer::Auto, lan, ms(10), wan, ms(5), false));
        assert!(!should_switch(Prefer::Auto, lan, ms(10), wan, ms(9), false));
        assert!(
            should_switch(Prefer::Auto, lan, ms(1), wan, ms(50), true),
            "stale moves on"
        );
    }

    #[test]
    fn a_lan_pin_keeps_the_local_network_unless_it_goes_away() {
        let ms = Duration::from_millis;
        let lan = a("192.168.1.4:1");
        let wan = a("203.0.113.9:1");
        assert!(!should_switch(Prefer::Lan, lan, ms(10), wan, ms(1), false));
        assert!(should_switch(Prefer::Lan, wan, ms(1), lan, ms(10), false));
        assert!(
            should_switch(Prefer::Lan, lan, ms(10), wan, ms(1), true),
            "never stuck"
        );
    }

    #[test]
    fn prefer_words_round_trip() {
        for p in [Prefer::Auto, Prefer::Lan, Prefer::Direct, Prefer::Relay] {
            assert_eq!(Prefer::parse(p.as_str()), Some(p));
            assert_eq!(Prefer::from_u8(p.to_u8()), p);
        }
        assert_eq!(Prefer::parse("nope"), None);
    }
}

#[cfg(test)]
mod lan_tests {
    use super::*;
    use crate::proto::NodeKind;

    fn a(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    fn info(endpoints: Vec<SocketAddr>) -> PeerInfo {
        let id = NodeIdentity::generate().unwrap();
        PeerInfo {
            node_key: id.public(),
            disco_key: id.disco.public(),
            quic_pin: id.cert_pin(),
            kind: NodeKind::Machine,
            machine_id: Some("m1".into()),
            name: "m1".into(),
            endpoints,
            online: true,
            version: crate::proto::VERSION,
            grant: None,
        }
    }

    fn candidates(e: &Engine) -> Vec<SocketAddr> {
        let mut c: Vec<SocketAddr> = e
            .peers()
            .iter()
            .flat_map(|p| {
                p.path
                    .lock()
                    .unwrap()
                    .candidates
                    .keys()
                    .copied()
                    .collect::<Vec<_>>()
            })
            .collect();
        c.sort();
        c
    }

    /// A peer that keeps naming new endpoints costs a bounded list, never the
    /// path in use, and every endpoint kept is still probed in turn.
    #[tokio::test]
    async fn a_peer_cannot_grow_its_endpoint_list_without_end() {
        let e = Engine::new(NodeIdentity::generate().unwrap(), 0, false)
            .await
            .unwrap();
        let many = |from: u16, n: u16| -> Vec<SocketAddr> {
            (from..from + n)
                .map(|p| SocketAddr::from(([127, 0, 0, 1], p)))
                .collect()
        };
        let theirs = NodeIdentity::generate().unwrap();
        let peer = PeerInfo {
            node_key: theirs.public(),
            disco_key: theirs.disco.public(),
            ..info(many(1000, 500))
        };
        e.set_peers(vec![peer.clone()]);
        assert!(candidates(&e).len() <= 64);
        let p = e.peer(&peer.node_key).unwrap();
        let used = a("203.0.113.9:41641");
        {
            let mut ps = p.path.lock().unwrap();
            ps.best = Some((used, Duration::from_millis(5), Instant::now()));
            ps.candidates.entry(used).or_default();
        }
        let sealer = Sealer::new(&theirs.disco, &e.identity.disco.public());
        for round in 0..20 {
            let cmm = sealer.seal(&Message::CallMeMaybe {
                endpoints: many(2000 + round * 32, 32),
            });
            e.on_disco(Path::Relay, Some(peer.node_key), &cmm);
        }
        assert!(candidates(&e).len() <= 65);
        assert!(candidates(&e).contains(&used));
        // Unanswered probes rotate through the list.
        {
            let mut ps = p.path.lock().unwrap();
            ps.best = None;
            for c in ps.candidates.values_mut() {
                c.last_ping = None;
            }
        }
        for _ in 0..5 {
            p.path.lock().unwrap().last_round = None;
            e.discover();
        }
        let ps = p.path.lock().unwrap();
        assert!(ps.candidates.values().all(|c| c.last_ping.is_some()));
    }

    /// A Space whose network refuses the local network (the internet-only default):
    /// its node never learns, pings, answers on or advertises a local address, so
    /// there is no packet for that network to refuse and count.
    #[tokio::test]
    async fn a_node_that_may_not_use_the_local_network_never_touches_it() {
        let e = Engine::new(NodeIdentity::generate().unwrap(), 0, false)
            .await
            .unwrap();
        e.set_lan_allowed(false);
        e.set_peers(vec![info(vec![
            a("192.168.0.20:41641"),
            a("10.1.2.3:1"),
            a("203.0.113.9:41641"),
        ])]);
        // Only the internet endpoint is a candidate.
        assert_eq!(candidates(&e), vec![a("203.0.113.9:41641")]);
        // Nothing leaves for a local address, whoever asks (a ping, a reply, the tunnel).
        for lan in [
            "192.168.0.20:41641",
            "10.1.2.3:1",
            "169.254.1.1:5",
            "[fd00::1]:9",
        ] {
            let err = e.send_udp(a(lan), b"x").unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{lan}");
        }
        let peer = e.peers().remove(0);
        e.ping(&peer, a("192.168.0.20:41641"));
        assert!(peer.path.lock().unwrap().pending.is_empty());
        // Our own local addresses are not advertised either.
        e.set_local_endpoints(vec![a("192.168.64.2:4000"), a("198.51.100.4:4000")]);
        assert_eq!(
            *e.local_endpoints.read().unwrap(),
            vec![a("198.51.100.4:4000")]
        );
    }

    /// Turning it off later forgets what was learned on the local network.
    #[tokio::test]
    async fn forbidding_the_local_network_later_drops_what_it_learned() {
        let e = Engine::new(NodeIdentity::generate().unwrap(), 0, false)
            .await
            .unwrap();
        e.set_peers(vec![info(vec![
            a("192.168.0.20:41641"),
            a("203.0.113.9:41641"),
        ])]);
        assert_eq!(candidates(&e).len(), 2);
        {
            let peer = e.peers().remove(0);
            peer.path.lock().unwrap().best = Some((
                a("192.168.0.20:41641"),
                Duration::from_millis(1),
                Instant::now(),
            ));
        }
        e.set_lan_allowed(false);
        assert_eq!(candidates(&e), vec![a("203.0.113.9:41641")]);
        assert!(e.peers()[0].path.lock().unwrap().best.is_none());
        // And allowed (the default) it is back to what it was.
        e.set_lan_allowed(true);
        assert_ne!(
            e.send_udp(a("192.168.0.20:41641"), b"x")
                .map_err(|e| e.kind()),
            Err(io::ErrorKind::PermissionDenied)
        );
    }
}

#[cfg(test)]
mod hostile_peer_tests {
    use super::*;
    use crate::proto::NodeKind;

    fn info(id: &NodeIdentity, disco_key: PublicKey) -> PeerInfo {
        PeerInfo {
            node_key: id.public(),
            disco_key,
            quic_pin: id.cert_pin(),
            kind: NodeKind::Client,
            machine_id: None,
            name: "c".into(),
            endpoints: vec![],
            online: true,
            version: crate::proto::VERSION,
            grant: None,
        }
    }

    /// A peer that asks for pings again and again (call-me-maybe names the
    /// endpoints) gets a bounded number of them.
    #[tokio::test]
    async fn a_peer_cannot_make_this_node_ping_without_end() {
        let e = Engine::new(NodeIdentity::generate().unwrap(), 0, false)
            .await
            .unwrap();
        let theirs = NodeIdentity::generate().unwrap();
        e.set_peers(vec![info(&theirs, theirs.disco.public())]);
        let sealer = Sealer::new(&theirs.disco, &e.identity.disco.public());
        for round in 0..40u16 {
            let endpoints = (0..32)
                .map(|i| SocketAddr::from(([127, 0, 0, 1], 20_000 + round * 32 + i)))
                .collect();
            let cmm = sealer.seal(&Message::CallMeMaybe { endpoints });
            e.on_disco(Path::Relay, Some(theirs.public()), &cmm);
        }
        let peer = e.peer(&theirs.public()).unwrap();
        let sent = peer.path.lock().unwrap().pending.len();
        assert!((32..=256).contains(&sent), "{sent} pings");
    }

    /// A peer that claims another's disco key changes nothing for that one,
    /// whichever the map lists last, nor when the claimant is removed.
    #[tokio::test]
    async fn a_claimed_disco_key_does_not_cut_off_its_owner() {
        let e = Engine::new(NodeIdentity::generate().unwrap(), 0, false)
            .await
            .unwrap();
        let owner = NodeIdentity::generate().unwrap();
        let claimant = NodeIdentity::generate().unwrap();
        let key = owner.disco.public();
        e.set_peers(vec![info(&owner, key), info(&claimant, key)]);
        let sealer = Sealer::new(&owner.disco, &e.identity.disco.public());
        let ping_from = |addr: SocketAddr| {
            let ping = sealer.seal(&Message::Ping {
                tx: rand::random(),
                node: owner.public(),
            });
            e.on_disco(Path::Direct(addr), None, &ping);
            let peer = e.peer(&owner.public()).unwrap();
            peer.path.lock().unwrap().candidates.contains_key(&addr)
        };
        assert!(ping_from(SocketAddr::from(([127, 0, 0, 1], 20_001))));
        // Its pong counts too.
        let peer = e.peer(&owner.public()).unwrap();
        let (tx, addr) = {
            let ps = peer.path.lock().unwrap();
            let (tx, (addr, _)) = ps.pending.iter().next().expect("pinged back");
            (*tx, *addr)
        };
        let pong = sealer.seal(&Message::Pong { tx, src: addr });
        e.on_disco(Path::Direct(addr), None, &pong);
        assert_eq!(peer.path(), Path::Direct(addr));
        e.remove_peer(&claimant.public());
        assert!(ping_from(SocketAddr::from(([127, 0, 0, 1], 20_002))));
    }

    /// A WireGuard packet that does not decrypt says nothing about its peer:
    /// its source is not taken as one of the peer's endpoints.
    #[tokio::test]
    async fn a_forged_packet_teaches_no_endpoint() {
        let e = Engine::new(NodeIdentity::generate().unwrap(), 0, false)
            .await
            .unwrap();
        let theirs = NodeIdentity::generate().unwrap();
        e.set_peers(vec![info(&theirs, theirs.disco.public())]);
        let peer = e.peer(&theirs.public()).unwrap();
        let from = |port: u16| SocketAddr::from(([127, 0, 0, 1], port));
        let knows = |a: SocketAddr| peer.path.lock().unwrap().candidates.contains_key(&a);

        // Transport data for the peer's session index, seen on the wire.
        let mut forged = vec![0u8; 64];
        forged[0] = 4;
        forged[4..8].copy_from_slice(&(peer.index << 8).to_le_bytes());
        e.on_datagram(Path::Direct(from(20_001)), None, &forged);
        assert!(!knows(from(20_001)), "learned from a forged packet");

        // The peer's own handshake does teach where it is.
        let mut tunn = Tunn::new(theirs.node.x25519(), e.me.x25519(), None, None, 1, None);
        let mut buf = vec![0u8; 256];
        let TunnResult::WriteToNetwork(init) = tunn.format_handshake_initiation(&mut buf, false)
        else {
            panic!("no handshake")
        };
        e.on_datagram(Path::Direct(from(20_002)), None, init);
        assert!(knows(from(20_002)));
    }

    /// Reading who a handshake is from costs a key agreement: not spent on
    /// one whose sender does not know this node's key.
    #[tokio::test]
    async fn a_handshake_without_a_valid_mac_is_not_read() {
        let e = Engine::new(NodeIdentity::generate().unwrap(), 0, false)
            .await
            .unwrap();
        let theirs = NodeIdentity::generate().unwrap();
        let mut tunn = Tunn::new(theirs.node.x25519(), e.me.x25519(), None, None, 1, None);
        let mut buf = vec![0u8; 256];
        let TunnResult::WriteToNetwork(init) = tunn.format_handshake_initiation(&mut buf, false)
        else {
            panic!("no handshake")
        };
        assert_eq!(e.handshake_sender(init), Some(theirs.public()));
        let mac1 = init.len() - 32;
        init[mac1] ^= 1;
        assert_eq!(e.handshake_sender(init), None);
    }

    /// QUIC waits out a `WouldBlock` by polling the UDP sockets. A full relay
    /// queue behind a direct path that fails must not be one: the sockets are
    /// writable, so QUIC would retry at once, without end.
    #[tokio::test]
    async fn a_full_relay_queue_drops_the_packet() {
        let e = Engine::new(NodeIdentity::generate().unwrap(), 0, false)
            .await
            .unwrap();
        let theirs = NodeIdentity::generate().unwrap();
        e.set_peers(vec![info(&theirs, theirs.disco.public())]);
        let (tx, _rx) = mpsc::channel(1);
        tx.try_send((theirs.public(), Vec::new())).unwrap();
        e.set_relay(Some(tx));
        e.set_lan_allowed(false);
        // Sending to it fails outright, as with no route to it.
        let unusable = SocketAddr::from(([192, 168, 0, 20], 41641));
        let peer = e.peer(&theirs.public()).unwrap();
        peer.path.lock().unwrap().best = Some((unusable, Duration::from_millis(1), Instant::now()));
        e.send_ip(theirs.addr(), &[0u8; 64]).unwrap();
    }
}

/// How QUIC waits for the UDP sockets. A socket is made to look full by
/// reporting `WouldBlock` to tokio, as a send on a full one does.
#[cfg(all(test, unix))]
mod writable_tests {
    use super::*;
    use quinn::{AsyncUdpSocket as _, UdpPoller};
    use std::pin::Pin;

    fn fill(sock: &UdpSocket) {
        let full = sock.try_io(tokio::io::Interest::WRITABLE, || {
            Err::<(), _>(io::ErrorKind::WouldBlock.into())
        });
        assert!(full.is_err());
    }

    async fn wait(mut poller: Pin<Box<dyn UdpPoller>>) {
        std::future::poll_fn(|cx| poller.as_mut().poll_writable(cx))
            .await
            .unwrap();
    }

    async fn engine() -> (Arc<Engine>, Arc<UdpSocket>, Option<Arc<UdpSocket>>) {
        let e = Engine::new(NodeIdentity::generate().unwrap(), 0, false)
            .await
            .unwrap();
        let (v4, v6) = {
            let s = e.sockets.read().unwrap();
            let s = s.as_ref().unwrap();
            (s.v4.clone(), s.v6.clone())
        };
        v4.writable().await.unwrap();
        if let Some(v6) = &v6 {
            v6.writable().await.unwrap();
        }
        (e, v4, v6)
    }

    #[tokio::test]
    async fn a_full_ipv6_socket_is_waited_for() {
        let (e, _v4, v6) = engine().await;
        let Some(v6) = v6 else {
            return; // No IPv6 here.
        };
        let sock = e.vnet.bind(0).unwrap();
        fill(&v6);
        let ready = tokio::time::timeout(Duration::from_millis(200), wait(sock.create_io_poller()));
        assert!(ready.await.is_err(), "QUIC would retry without end");
    }

    #[tokio::test]
    async fn every_connection_waiting_on_a_full_socket_is_woken() {
        let (e, v4, _v6) = engine().await;
        let sock = e.vnet.bind(0).unwrap();
        fill(&v4);
        let mut waiting = tokio::task::JoinSet::new();
        for _ in 0..3 {
            waiting.spawn(wait(sock.clone().create_io_poller()));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(waiting.try_join_next().is_none(), "the socket is full");
        // Shutting down its sending half makes the system report it again.
        // Not both halves: the engine still receives on it, and on Linux a
        // receive on one shut for reading is `WouldBlock` while tokio counts
        // it as readable for good, so `recv_from` never yields the thread.
        let to = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sock = socket2::SockRef::from(&*v4);
        sock.connect(&to.local_addr().unwrap().into()).unwrap();
        sock.shutdown(std::net::Shutdown::Write).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(woken) = waiting.join_next().await {
                woken.unwrap();
            }
        })
        .await
        .expect("a waiting connection was never woken");
    }
}
