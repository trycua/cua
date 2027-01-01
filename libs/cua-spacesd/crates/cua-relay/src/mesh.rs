// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The mesh coordinator and encrypted relay (`GET /v1/mesh/connect`).
//!
//! Devices and machines run a userspace WireGuard®-based node (the MIT
//! `cua-mesh` crate) and keep one WebSocket here. The relay:
//!
//! - **checks who each node is**: a machine by its machine token (or a
//!   static registration token), a client device by its account token and
//!   enrolled-device session; every node proves its WireGuard key;
//! - **turns accounts, devices and share lists into peer rules**: a client
//!   device peers with the machines its account owns or was shared (and
//!   whose sharing is on); a machine sees each client with the identity a
//!   relay assertion would carry (account, email, role). An account's own
//!   hosts also peer with each other (never another account's machines,
//!   static machines or the Spaces a host provides), each seen with the
//!   [`proto::ROLE_MACHINE`] grant: a gang's rank traffic between the
//!   owner's machines (CUA-1783). In static mode a
//!   client pairs with a machine by proving it holds that machine's env
//!   token; the machine checks the proof and approves (the relay only
//!   passes it along);
//! - **distributes keys and endpoints** (the network map), recomputed when
//!   any of that changes, and sent to the nodes whose map it changes, on the
//!   relay's monthly budget and at each account's own pace ([`crate::fair`]);
//! - **relays packets** between two peers only, and only WireGuard or
//!   disco ciphertext: it never holds a session key, so it cannot read
//!   or alter a session;
//! - **answers STUN** (`--mesh-stun-listen`), so nodes learn their public
//!   address;
//! - **meters mesh sessions** (CUA-1506) like its HTTPS path: an account
//!   machine reports the streams its peers hold open ([`proto::ClientMsg::Usage`]),
//!   and each report feeds the same allowance meter, only for peers in the
//!   machine's own map (owner, share list, team) and as the account the
//!   relay itself knows for that peer's key. Relayed WireGuard packets
//!   between the pair count toward relay hours; a direct path does not.
//!
//! The registry (node keys, endpoints, pairings) persists next to the state
//! file, so a restart loses nothing; peers keep their sessions meanwhile.
//! Writes are coalesced (one compact JSON write per burst of changes, done
//! off the async workers); a new node waits for the write that covers it
//! before it is welcomed, and a pairing is confirmed only once saved. A
//! failed write is counted and reported ([`crate::storage`]) and retried
//! with backoff. A change to nothing but when a node was last seen (every
//! reconnect, disconnect and endpoint report) is written at most once per
//! [`LAST_SEEN_SAVE_EVERY`] and at shutdown: rewriting the whole registry
//! for each one kept the relay serializing megabytes several times a second
//! under reconnect churn (20 Nov 2026). The registry is also soft state: every node registers
//! again when it reconnects, so a lost write costs at most a reconnect.
//!
//! **Joining and revoking.** A credential is checked before the WebSocket
//! upgrade, and the upgrade and the hello then take as long as the client
//! likes. So a connection keeps what it authenticated with ([`Joining`]) and
//! [`check_join`] decides again, under the locks of the insert, when its node
//! is registered and when its connection goes live. Whoever revokes a
//! credential changes its store first and then drops the nodes that used it:
//! a join either sees the change or is dropped by it. An account erasure
//! changes several stores, so it keeps the account out of the mesh for as long
//! as it runs ([`Relay::begin_erase`]); from then on `grants` refuses the
//! account tokens issued before it.
//!
//! **Limits per account.** A node key costs its client nothing, so whatever
//! an account can use up is counted per account, not per key:
//!
//! - it keeps at most [`MAX_CLIENTS_PER_ACCOUNT`] client nodes, and one
//!   enrolled device at most [`MAX_CLIENTS_PER_DEVICE`] of them. A new node
//!   past that replaces the one offline for longest; when every one of them is
//!   connected, the new node is refused. (Machines are capped by the directory,
//!   one node each.)
//! - it adds at most [`MAX_NEW_NODES_PER_WINDOW`] nodes to the registry, and
//!   makes at most [`MAX_ACCOUNT_CONNECTS_PER_WINDOW`] client connects, per
//!   [`CONNECT_WINDOW`].
//!
//! A refused join changes nothing, so it never causes a registry write. The
//! pairing requests a static relay holds are capped per client too
//! ([`PairSource`]).
//!
//! **Lock order** (outermost first; skipping some is fine, going back is not):
//!
//! 1. `writing` (the registry file)
//! 2. `Relay::machines`
//! 3. `nodes`
//! 4. `pairs`
//! 5. `conns`
//! 6. one leaf at a time: a connection's `allowed`, `joining`, `pending`,
//!    `denied`, `pair_seen`, `new_nodes`, `endpoint_changes`, `fair`, and the
//!    locks inside the directory, the device store (its audit log too),
//!    `grants`, [`crate::erasure`] and [`crate::egress`], which never call
//!    back into the mesh.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use axum::extract::ws::{close_code, CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::{header, Extensions, HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use cua_mesh::proto::{self, ClientMsg, Grant, Mode, NodeKind, PeerInfo, ServerMsg};
use cua_mesh::{PublicKey, SecretKey};
use futures_util::{SinkExt as _, StreamExt as _};
use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

use crate::devices::AuditEvent;
use crate::directory::MACHINE_TOKEN_PREFIX;
use crate::egress::{self, Class};
use crate::fair;
use crate::meter::MeterStream;
use crate::oidc::Identity;
use crate::server::{account_token, bearer, Machine, Registrant, Relay};
use crate::storage::{store, Storage};
use crate::valid_machine_id;

/// How long an account client's connection lasts before it reconnects with
/// a fresh account token.
const MAX_ACCOUNT_SESSION: Duration = Duration::from_secs(12 * 3600);
/// A connection that says nothing for this long is dropped (nodes ping
/// every 15 s).
const IDLE: Duration = Duration::from_secs(60);
/// How long a connection the relay ended may take to receive the reason.
const CLOSE_FLUSH: Duration = Duration::from_secs(2);
/// Nodes not seen for this long are forgotten.
const FORGET_AFTER_SECS: u64 = 30 * 86_400;
/// Unpaired static-relay clients connected at once.
const MAX_ANONYMOUS: usize = 1024;
/// Queued messages per connection before relayed packets are dropped (UDP
/// semantics, QUIC retransmits).
const QUEUE: usize = 1024;
/// Bytes of relayed packets queued per connection before more are dropped:
/// a full [`QUEUE`] of WireGuard packets fits. A packet may be up to
/// [`proto::MAX_RELAY_PACKET`], so their number alone would let a node that
/// stops reading hold 64 MiB.
const QUEUE_BYTES: usize = 2 << 20;
/// The same over every connection, so that many nodes that stop reading
/// cannot fill the relay's memory together.
const QUEUES_BYTES: usize = 256 << 20;
/// What a connection may queue though [`QUEUES_BYTES`] is spent: a node that
/// reads keeps its queue this short, and does not lose packets to those that
/// do not. Two of the largest packets.
const QUEUE_SHARE_BYTES: usize = 2 * (proto::MAX_RELAY_PACKET + FRAME_HEAD);
/// What [`proto::frame`] puts before a packet.
const FRAME_HEAD: usize = 33;
/// Most streams one usage report may hold open for one peer.
const MAX_OPEN_PER_PEER: u32 = 64;
/// How often a machine's metered mesh sessions are checked for relayed
/// packets (relay hours).
/// How long a peer whose new session an enforced plan refused stays out of
/// the machine's map (a retry after that is refused again while over).
const DENY_FOR: Duration = Duration::from_secs(30);

/// Connects one node may make per [`CONNECT_WINDOW`] before it is told to
/// retry later (a client stuck in a reconnect loop must not hammer the
/// relay: the node's own backoff keeps well under this).
const MAX_CONNECTS_PER_WINDOW: usize = 10;
const CONNECT_WINDOW: Duration = Duration::from_secs(60);

/// Client nodes one account may have in the registry, connected or not.
/// Enough for every device an account may enroll
/// ([`crate::devices::MAX_DEVICES_PER_ACCOUNT`]) to run four.
pub const MAX_CLIENTS_PER_ACCOUNT: usize = 256;
/// Client nodes one enrolled device may have among them, so one device cannot
/// push out the others'.
pub const MAX_CLIENTS_PER_DEVICE: usize = 64;
/// Client connects one account may make per [`CONNECT_WINDOW`], over all its
/// node keys: a full account reconnects four times over.
pub const MAX_ACCOUNT_CONNECTS_PER_WINDOW: usize = 4 * MAX_CLIENTS_PER_ACCOUNT;
/// Nodes one account or static token may add to the registry per
/// [`CONNECT_WINDOW`] (or as many as it may have machines, if that is more).
/// Each is a registry write; a node that comes back with its key is not new.
pub const MAX_NEW_NODES_PER_WINDOW: usize = 60;

/// Pairing requests waiting for their machine's answer, in all ...
const MAX_PENDING_PAIRS: usize = 1024;
/// ... from one [`PairSource`] (clients behind one address share it) ...
const MAX_PENDING_PAIRS_PER_SOURCE: usize = 64;
/// ... and from one node.
const MAX_PENDING_PAIRS_PER_NODE: usize = 8;
/// How long a machine has to answer a pairing request.
const PAIR_ANSWER_WITHIN: Duration = Duration::from_secs(30);
/// How long a refused connect is held open before the refusal is sent.
const LIMITED_HOLD_S: u64 = 5;
/// A node that keeps being refused is logged on its first refusal, then once
/// per this interval with the count since (a client stuck in a reconnect loop
/// would otherwise flood the logs).
const LIMITED_LOG_INTERVAL: Duration = Duration::from_secs(300);

/// What to log for a refused connect (see [`MeshState::limited_log`]).
#[derive(Debug, PartialEq, Eq)]
enum LimitedLog {
    /// First refusal in an interval: log the refusal itself.
    First,
    /// A refusal that ends an interval with more refusals: log this many
    /// refused since the last line.
    Summary(u64),
    /// Already logged this interval.
    Quiet,
}

/// Most time a change to only `last_seen` waits before the registry is
/// written. `last_seen` decides when a node is forgotten
/// ([`FORGET_AFTER_SECS`], 30 days), so minutes of it lost to a crash do
/// not matter; a clean shutdown writes it anyway.
pub const LAST_SEEN_SAVE_EVERY: Duration = Duration::from_secs(300);

/// What a node says about itself goes into the network map of every peer. So
/// each field has a fixed form or a small size (the keys are fixed by their
/// type), and may change only so often: too little to carry traffic.
///
/// Hex digits of a [`ClientMsg::Hello`]'s `quic_pin`, a SHA-256.
const QUIC_PIN_LEN: usize = 64;
/// Characters of a display name that are passed on.
const NAME_MAX: usize = 64;
/// Endpoints of a node that are passed on.
const MAX_ENDPOINTS: usize = 32;
/// Times a node may change its endpoints per [`CONNECT_WINDOW`], over all its
/// connections and with what it says when it connects. A node looks for changes every 2 seconds and rarely finds
/// one; past this the latest ones wait for their turn.
const MAX_ENDPOINT_CHANGES_PER_WINDOW: usize = 20;

/// Least time between two [`ServerMsg::RelayUnavailable`] notices to a node.
const UNAVAILABLE_NOTICE_EVERY: Duration = Duration::from_secs(30);
/// Discovery packets one node may send each peer through the relay past its
/// traffic budget: the engine sends one call-me-maybe every 5 seconds, and a
/// few more when its endpoints change.
const DISCOVERY_PER_SEC: f64 = 1.0;
const DISCOVERY_BURST: f64 = 16.0;
/// Pairing requests one connection may have passed on.
const PAIRING_PER_SEC: f64 = 1.0;
const PAIRING_BURST: f64 = 32.0;
/// A pairing proof is a hex HMAC-SHA256.
const PAIR_PROOF_LEN: usize = 64;
/// Characters of a machine's reason for a pairing answer that are passed on.
const PAIR_REASON_MAX: usize = 200;
/// Longest machine id a pairing may name.
const PAIR_ID_MAX: usize = 128;
/// The longest pairing answer: both texts (a character takes at most 6 bytes
/// in JSON) and the message around them.
const PAIR_ANSWER_MAX: usize = 6 * (PAIR_REASON_MAX + PAIR_ID_MAX) + 128;

/// Per-connection WebSocket read buffer: room for a few relayed packets
/// (a larger message grows it for that read).
const MESH_READ_BUFFER: usize = 16 * 1024;

/// Least time between two network map recomputations.
const RECOMPUTE_GAP: Duration = Duration::from_millis(250);
/// A recomputation pass slower than this is logged at warn level.
const SLOW_RECOMPUTE: Duration = Duration::from_secs(1);

const ATTRIBUTE_EVERY: Duration = Duration::from_secs(5);
/// Relayed packets of a pair are noted at most this often.
const PAIR_MARK_EVERY: Duration = Duration::from_secs(1);
/// Pair activity older than this is forgotten.
const PAIR_FORGET: Duration = Duration::from_secs(120);

/// Who a node is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Owner {
    /// A hosted machine.
    Machine {
        id: String,
        /// `account:<owner>` or `static:<token tag>`
        /// ([`Relay::registrant_name`]).
        registrant: String,
    },
    /// A client device of an account.
    Account {
        user: String,
        account: String,
        #[serde(default)]
        email: Option<String>,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        device: Option<String>,
    },
    /// A client of a static-token relay (peers only by pairing).
    Static,
}

impl Owner {
    /// The account or static token its nodes count against (`None`: a static
    /// relay's client, which is only stored once a machine accepted it).
    fn registrant(&self) -> Option<String> {
        match self {
            Self::Machine { registrant, .. } => Some(registrant.clone()),
            Self::Account { account, .. } => Some(crate::server::account_registrant(account)),
            Self::Static => None,
        }
    }
}

/// Whether a machine's registrant is an account (else a static token).
fn is_account(registrant: &str) -> bool {
    registrant.starts_with("account:")
}

/// What a connection authenticated with, kept so the join can be checked
/// again when it is committed.
struct Joining {
    owner: Owner,
    /// Hash of the machine token (a machine of an account).
    token_sha256: Option<String>,
    /// Withdrawn when the account is erased (a client of an account).
    ticket: Option<JoinTicket>,
}

/// An account client's entry in [`MeshState::joining`] until it is live.
struct JoinTicket {
    mesh: Arc<MeshState>,
    id: u64,
    /// When its account token was issued.
    issued_at: Option<u64>,
}

impl JoinTicket {
    fn new(mesh: &Arc<MeshState>, who: &Identity) -> Self {
        let id = mesh.generation.fetch_add(1, Ordering::SeqCst) + 1;
        mesh.joining
            .lock()
            .expect("joining")
            .insert(id, (who.account.clone(), who.user.clone()));
        Self {
            mesh: mesh.clone(),
            id,
            issued_at: who.issued_at,
        }
    }

    /// Whether no erasure of its account withdrew it.
    fn is_valid(&self) -> bool {
        self.mesh
            .joining
            .lock()
            .expect("joining")
            .contains_key(&self.id)
    }
}

impl Drop for JoinTicket {
    fn drop(&mut self) {
        self.mesh.joining.lock().expect("joining").remove(&self.id);
    }
}

/// Why a node may not join: an HTTP answer before the upgrade, a close frame
/// after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Refusal {
    status: StatusCode,
    code: u16,
    reason: &'static str,
}

impl Refusal {
    const fn new(status: StatusCode, code: u16, reason: &'static str) -> Self {
        Self {
            status,
            code,
            reason,
        }
    }

    const DRAINING: Self = Self::new(
        StatusCode::SERVICE_UNAVAILABLE,
        proto::CLOSE_RELAY_CHANGED,
        "the relay is restarting: reconnect",
    );
    const MACHINE_REVOKED: Self = Self::new(
        StatusCode::UNAUTHORIZED,
        proto::CLOSE_ERASED,
        "the machine was removed or its token was replaced",
    );
    const DETACHED: Self = Self::new(
        StatusCode::FORBIDDEN,
        proto::CLOSE_ERASED,
        crate::api::DETACHED_MESSAGE,
    );
    const ACCOUNT_MACHINE: Self = Self::new(
        StatusCode::CONFLICT,
        close_code::POLICY,
        "machine id is registered to an account",
    );
    const OTHER_TOKEN: Self = Self::new(
        StatusCode::CONFLICT,
        close_code::POLICY,
        "machine id joined with another token",
    );
    const TOKEN_LIMIT: Self = Self::new(
        StatusCode::TOO_MANY_REQUESTS,
        close_code::AGAIN,
        "machine limit for this token reached",
    );
    const TOO_MANY_UNPAIRED: Self = Self::new(
        StatusCode::SERVICE_UNAVAILABLE,
        close_code::AGAIN,
        "too many unpaired mesh clients; retry later",
    );
    const ACCOUNT_LIMIT: Self = Self::new(
        StatusCode::TOO_MANY_REQUESTS,
        close_code::AGAIN,
        "mesh client limit for this account reached: disconnect one first",
    );
    const DEVICE_LIMIT: Self = Self::new(
        StatusCode::TOO_MANY_REQUESTS,
        close_code::AGAIN,
        "mesh client limit for this device reached: disconnect one first",
    );
    /// The node waits as long as the reason says ([`proto::parse_retry_after`]):
    /// one [`CONNECT_WINDOW`].
    const TOO_MANY_NEW: Self = Self::new(
        StatusCode::TOO_MANY_REQUESTS,
        proto::CLOSE_RATE_LIMITED,
        "too many new mesh nodes: retry after 60 s",
    );
    const DEVICE: Self = Self::new(
        StatusCode::FORBIDDEN,
        proto::CLOSE_DEVICE,
        "the device is no longer enrolled or was revoked",
    );
    const ERASED: Self = Self::new(
        StatusCode::UNAUTHORIZED,
        proto::CLOSE_ERASED,
        crate::erasure::ERASED,
    );
    const OTHER_OWNER: Self = Self::new(
        StatusCode::CONFLICT,
        close_code::POLICY,
        "this node key belongs to another owner",
    );
    const REPLACED: Self = Self::new(
        StatusCode::CONFLICT,
        proto::CLOSE_REPLACED,
        "replaced: another connection of the same node took over",
    );
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Node {
    node_key: PublicKey,
    disco_key: PublicKey,
    quic_pin: String,
    kind: NodeKind,
    owner: Owner,
    #[serde(default)]
    name: String,
    /// Where the node says it can be reached (up to 32). Never written to
    /// disk: a node reports them again on every connect, and a relay that
    /// restarts has no use for an old address.
    #[serde(default, skip_serializing)]
    endpoints: Vec<SocketAddr>,
    version: u32,
    last_seen: u64,
    #[serde(default)]
    ephemeral: bool,
    /// Monotonic session generation that last registered this node in memory
    /// (`0` for entries loaded from disk). Guards disconnect cleanup so an
    /// exiting session cannot remove a newer session's node before or after it
    /// enters `conns`.
    #[serde(skip)]
    generation: u64,
    /// Hash of the machine token it last registered with (a machine of an
    /// account; `None` for entries loaded from disk).
    #[serde(skip)]
    token_sha256: Option<String>,
    /// Registered by a join whose connection is not live yet: in use, though
    /// not in `conns`.
    #[serde(skip)]
    joining: bool,
}

impl Node {
    fn machine_id(&self) -> Option<&str> {
        match &self.owner {
            Owner::Machine { id, .. } => Some(id),
            _ => None,
        }
    }

    fn identity(&self) -> Option<Identity> {
        match &self.owner {
            Owner::Account {
                user,
                account,
                email,
                name,
                ..
            } => Some(Identity {
                user: user.clone(),
                account: account.clone(),
                email: email.clone(),
                name: name.clone(),
                auth_time: None,
                issued_at: None,
                mfa: false,
                azp: None,
                orgs: Vec::new(),
            }),
            _ => None,
        }
    }

    fn info(&self, online: bool, grant: Option<Grant>) -> PeerInfo {
        PeerInfo {
            node_key: self.node_key,
            disco_key: self.disco_key,
            quic_pin: self.quic_pin.clone(),
            kind: self.kind,
            machine_id: self.machine_id().map(str::to_owned),
            name: self.name.clone(),
            endpoints: self.endpoints.clone(),
            online,
            version: self.version,
            grant,
        }
    }
}

/// Whether `pin` has the form of a [`ClientMsg::Hello`]'s `quic_pin`.
fn is_quic_pin(pin: &str) -> bool {
    pin.len() == QUIC_PIN_LEN && pin.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The part of a display name that is passed on.
fn short_name(name: &str) -> String {
    name.chars().take(NAME_MAX).collect()
}

/// Whether `MeshState::encode` persists a node with these attributes.
fn is_stored(ephemeral: bool, owner: &Owner, paired: bool) -> bool {
    !ephemeral && (*owner != Owner::Static || paired)
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Persisted {
    nodes: Vec<Node>,
    /// `(machine id, client key)` pairings of static machines.
    pairs: Vec<(String, PublicKey)>,
}

/// What waits in one connection's queue, apart from small control messages
/// (their number is bounded by [`QUEUE`]).
#[derive(Default)]
struct Queued {
    /// Bytes of relayed packets (see [`QUEUE_BYTES`]).
    packets: AtomicUsize,
    /// The same over every connection.
    all: Arc<AtomicUsize>,
    /// A network map waits. One may be large, and the next replaces it, so a
    /// node that does not read is not queued another.
    netmap: AtomicBool,
}

impl Queued {
    fn new(all: &Arc<AtomicUsize>) -> Arc<Self> {
        Arc::new(Self {
            all: all.clone(),
            ..Self::default()
        })
    }

    /// Room for a packet of `bytes`, if there is any.
    fn packet(self: &Arc<Self>, bytes: usize) -> Option<Waiting> {
        let held = self
            .packets
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |held| {
                held.checked_add(bytes).filter(|n| *n <= QUEUE_BYTES)
            })
            .ok()?;
        let all = self.all.fetch_add(bytes, Ordering::AcqRel);
        // Gives both back when it does not fit after all.
        let waiting = Waiting::Packet(self.clone(), bytes);
        (all + bytes <= QUEUES_BYTES || held + bytes <= QUEUE_SHARE_BYTES).then_some(waiting)
    }

    /// The place of the one network map, if it is free.
    fn netmap(self: &Arc<Self>) -> Option<Waiting> {
        let free = !self.netmap.swap(true, Ordering::AcqRel);
        free.then(|| Waiting::Netmap(self.clone()))
    }
}

/// A message counted in [`Queued`] until this is dropped. It goes with the
/// message, so it is given back however that leaves the queue.
enum Waiting {
    Packet(Arc<Queued>, usize),
    Netmap(Arc<Queued>),
}

impl Waiting {
    /// `data`, counted for as long as it is held.
    fn with(self, data: Vec<u8>) -> bytes::Bytes {
        struct Held(Vec<u8>, #[allow(dead_code)] Waiting);
        impl AsRef<[u8]> for Held {
            fn as_ref(&self) -> &[u8] {
                &self.0
            }
        }
        bytes::Bytes::from_owner(Held(data, self))
    }

    /// `message` as text, counted for as long as it is held.
    fn text(self, message: String) -> Message {
        let text = axum::extract::ws::Utf8Bytes::try_from(self.with(message.into_bytes()));
        Message::Text(text.expect("it was a String"))
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        match self {
            Self::Packet(queued, bytes) => {
                queued.packets.fetch_sub(*bytes, Ordering::AcqRel);
                queued.all.fetch_sub(*bytes, Ordering::AcqRel);
            }
            Self::Netmap(queued) => queued.netmap.store(false, Ordering::Release),
        }
    }
}

struct Conn {
    tx: mpsc::Sender<Message>,
    /// What waits in `tx`.
    queued: Arc<Queued>,
    /// Who this connection authenticated as (its node may meanwhile be
    /// registered again by a newer one).
    owner: Owner,
    /// Hash of the machine token (a machine of an account).
    token_sha256: Option<String>,
    /// Cancelled when the relay ends the connection: nothing more is read
    /// from it, whether or not the node honours the close frame.
    ended: CancellationToken,
    generation: u64,
    since: Instant,
    /// Peer keys this node may send relayed packets to.
    allowed: Arc<RwLock<HashSet<PublicKey>>>,
    /// The last network map queued to `tx` (`None` until the first one was).
    netmap: Option<Arc<fair::Map>>,
    /// Whether the most recent delivery attempt deferred because `tx` was
    /// full, the map before it still waited there, or the budget's next block
    /// was being saved.
    /// Only the `false -> true` transition kicks an immediate recompute so a
    /// persistently stalled client falls back to the 2 s periodic tick instead
    /// of pinning the relay in a ~4 Hz full-fleet recompute loop.
    netmap_deferred: bool,
    /// Its map changed and waits for its account's pace or the budget.
    netmap_held: bool,
}

impl Conn {
    fn new(
        tx: mpsc::Sender<Message>,
        owner: Owner,
        generation: u64,
        allowed: Arc<RwLock<HashSet<PublicKey>>>,
    ) -> Self {
        Self {
            tx,
            queued: Arc::default(),
            owner,
            token_sha256: None,
            ended: CancellationToken::new(),
            generation,
            since: Instant::now(),
            allowed,
            netmap: None,
            netmap_deferred: false,
            netmap_held: false,
        }
    }

    /// Ends the connection now: it relays nothing more and is told why.
    fn end(self, code: u16, reason: &str) {
        self.allowed.write().expect("allowed").clear();
        let _ = self.tx.try_send(close(code, reason));
        self.ended.cancel();
    }
}

/// Who a pairing request counts against. A static relay's client makes up its
/// own node key, so that key alone would limit nothing.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum PairSource {
    Account(String),
    /// The client's address, or its /64 (one IPv6 host has a whole /64).
    Network(IpAddr),
    /// The address is not known (a relay served without a TCP peer).
    Node(PublicKey),
}

impl PairSource {
    fn new(owner: &Owner, ip: Option<IpAddr>, node: PublicKey) -> Self {
        match (owner, ip) {
            (Owner::Account { account, .. }, _) => Self::Account(account.clone()),
            (_, Some(IpAddr::V6(ip))) => {
                let network = u128::from(ip) & (u128::MAX << 64);
                Self::Network(Ipv6Addr::from(network).into())
            }
            (_, Some(ip)) => Self::Network(ip),
            (_, None) => Self::Node(node),
        }
    }
}

struct PendingPair {
    client: PublicKey,
    source: PairSource,
    machine_id: String,
    /// The node the request was sent to: only its answer counts.
    machine_key: PublicKey,
    expires: Instant,
}

/// Mesh settings of a relay.
#[derive(Debug, Clone)]
pub struct MeshConfig {
    /// Serve the mesh at all.
    pub enabled: bool,
    /// Relay packets between peers (the encrypted fallback).
    pub relay: bool,
    /// STUN servers advertised to nodes (`host:port`).
    pub stun: Vec<String>,
}

impl Default for MeshConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            relay: true,
            stun: Vec::new(),
        }
    }
}

/// The coordinator's state.
pub struct MeshState {
    path: Option<PathBuf>,
    nodes: Mutex<HashMap<PublicKey, Node>>,
    pairs: Mutex<BTreeSet<(String, PublicKey)>>,
    conns: Mutex<HashMap<PublicKey, Conn>>,
    /// Bytes of relayed packets queued over every connection.
    queued: Arc<AtomicUsize>,
    pending: Mutex<HashMap<String, PendingPair>>,
    joining: Mutex<HashMap<u64, (String, String)>>,
    /// Held while the registry is encoded and written, so an older snapshot
    /// never lands on disk after a newer one (an erased account's).
    writing: Mutex<()>,
    generation: AtomicU64,
    kick: Notify,
    dirty: Notify,
    /// Bytes relayed (ciphertext).
    pub relayed_bytes: AtomicU64,
    /// Packets dropped because the destination was offline, not a peer or
    /// slow.
    pub dropped: AtomicU64,
    /// When WireGuard packets between two nodes (the pair, in key order)
    /// were last relayed: mesh sessions crossing the relay use relay hours.
    pair_seen: Mutex<HashMap<(PublicKey, PublicKey), Instant>>,
    /// Usage reports machines sent (CUA-1506).
    usage_reports: AtomicU64,
    /// Report entries ignored: a peer outside the machine's map, a user that
    /// is not the peer's own, or not an account machine.
    usage_rejected: AtomicU64,
    /// Mesh streams metered now.
    metered_streams: AtomicU64,
    /// `(machine node, peer node)` pairs whose new session an enforced plan
    /// refused, until the instant: the peer is left out of that machine's
    /// map (and its relayed packets dropped) meanwhile.
    denied: Mutex<HashMap<(PublicKey, PublicKey), Instant>>,
    /// Sessions refused by an enforced plan since start.
    sessions_refused: AtomicU64,
    /// When each node connected lately (see [`MeshState::admit`]).
    connects: Mutex<Recent<PublicKey>>,
    /// When each account's clients connected lately, whatever their keys.
    account_connects: Mutex<Recent<String>>,
    /// When each registrant ([`Owner::registrant`]) lately added a node to the
    /// registry.
    new_nodes: Mutex<Recent<String>>,
    /// When each node changed its endpoints lately.
    endpoint_changes: Mutex<Recent<PublicKey>>,
    /// Connects turned away for coming too often since start.
    reconnects_limited: AtomicU64,
    /// Duration of the most recent network map recomputation in microseconds.
    recompute_last_us: AtomicU64,
    /// Network maps deferred for retry because the connection's queue was full
    /// or the budget's next block was being saved.
    netmap_deferred: AtomicU64,
    /// Network maps held back ([`fair`]) since start.
    netmap_held: AtomicU64,
    /// What each account's maps and discovery packets used lately.
    fair: Mutex<fair::Ledger>,
    hashes: fair::Hashes,
    /// Network maps written out as JSON since start.
    #[cfg(test)]
    netmaps_written: AtomicU64,
    /// Per node: when its refusals were last logged, and how many came since.
    limited_logs: Mutex<HashMap<PublicKey, (Instant, u64)>>,
    /// Where write failures are counted and reported.
    storage: Arc<Storage>,
    /// Saves asked for (a counter) ...
    save_asked: AtomicU64,
    /// ... and the last one done: (the counter it covered, whether it was
    /// written).
    saved: tokio::sync::watch::Sender<(u64, bool)>,
    /// Only `last_seen` changed since the last write (see
    /// [`LAST_SEEN_SAVE_EVERY`]).
    stale: AtomicBool,
}

impl std::fmt::Debug for MeshState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MeshState")
            .field("nodes", &self.nodes.lock().expect("nodes").len())
            .finish()
    }
}

impl MeshState {
    /// A network map is about to be written out.
    #[cfg(test)]
    fn note_written(&self) {
        assert!(self.fair.try_lock().is_ok(), "the ledger is locked");
        self.netmaps_written.fetch_add(1, Ordering::Relaxed);
    }

    /// Loads the registry from `path` (missing: empty).
    pub fn open(path: Option<PathBuf>) -> std::io::Result<Self> {
        Self::open_with(path, Arc::default())
    }

    /// [`MeshState::open`], reporting writes to `storage`. Temp files an
    /// interrupted write left are removed first.
    pub fn open_with(path: Option<PathBuf>, storage: Arc<Storage>) -> std::io::Result<Self> {
        if let Some(p) = &path {
            crate::assertion::remove_stale_temps(p)?;
        }
        let persisted: Persisted = match &path {
            Some(p) => match std::fs::read_to_string(p) {
                Ok(raw) => serde_json::from_str(&raw)
                    .map_err(|e| std::io::Error::other(format!("{}: {e}", p.display())))?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Persisted::default(),
                Err(e) => return Err(e),
            },
            None => Persisted::default(),
        };
        let now = crate::assertion::now_secs();
        let mut nodes: HashMap<PublicKey, Node> = persisted
            .nodes
            .into_iter()
            .filter(|n| !n.ephemeral && n.last_seen + FORGET_AFTER_SECS > now)
            // Registered before pins were checked. No peer can connect to it,
            // and it is known again once it says a real one.
            .filter(|n| is_quic_pin(&n.quic_pin))
            .map(|mut n| {
                // Registries written before endpoints stopped being
                // persisted still carry them.
                n.endpoints.clear();
                (n.node_key, n)
            })
            .collect();
        trim_accounts(&mut nodes);
        Ok(Self {
            path,
            nodes: Mutex::new(nodes),
            pairs: Mutex::new(persisted.pairs.into_iter().collect()),
            conns: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            joining: Mutex::default(),
            writing: Mutex::new(()),
            generation: AtomicU64::new(0),
            kick: Notify::new(),
            dirty: Notify::new(),
            relayed_bytes: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            queued: Arc::default(),
            pair_seen: Mutex::new(HashMap::new()),
            usage_reports: AtomicU64::new(0),
            usage_rejected: AtomicU64::new(0),
            metered_streams: AtomicU64::new(0),
            denied: Mutex::new(HashMap::new()),
            sessions_refused: AtomicU64::new(0),
            connects: Mutex::default(),
            account_connects: Mutex::default(),
            new_nodes: Mutex::default(),
            endpoint_changes: Mutex::default(),
            reconnects_limited: AtomicU64::new(0),
            recompute_last_us: AtomicU64::new(0),
            netmap_deferred: AtomicU64::new(0),
            netmap_held: AtomicU64::default(),
            fair: Mutex::default(),
            hashes: fair::Hashes::default(),
            #[cfg(test)]
            netmaps_written: AtomicU64::default(),
            limited_logs: Mutex::default(),
            storage,
            save_asked: AtomicU64::new(0),
            saved: tokio::sync::watch::channel((0, true)).0,
            stale: AtomicBool::new(false),
        })
    }

    /// Emails the registry holds for `account`'s client devices.
    pub fn emails_of(&self, account: &str) -> Vec<String> {
        self.nodes
            .lock()
            .expect("nodes")
            .values()
            .filter_map(|n| match &n.owner {
                Owner::Account {
                    account: a,
                    user,
                    email: Some(e),
                    ..
                } if a == account || user == account => Some(e.clone()),
                _ => None,
            })
            .collect()
    }

    /// Account deletion: forgets `account`'s nodes (its client devices and
    /// the machines it registered), their pairings (those of `machines`
    /// too), connections, pending pairs and activity, then rewrites the
    /// registry. A client of the account that authenticated before this and
    /// has not joined yet is refused when it does. Returns the nodes removed.
    /// Callers follow with [`Self::changed`] so the remaining nodes' maps
    /// drop the removed peers.
    pub fn erase_account(&self, account: &str, machines: &[String]) -> std::io::Result<usize> {
        let registrant = crate::server::account_registrant(account);
        let mine = |owner: &Owner| match owner {
            Owner::Account {
                user, account: a, ..
            } => a == account || user == account,
            Owner::Machine { registrant: r, .. } => *r == registrant,
            Owner::Static => false,
        };
        let mut removed_keys: HashSet<PublicKey> = HashSet::new();
        let mut removed_machines: HashSet<String> = machines.iter().cloned().collect();
        {
            let mut nodes = self.nodes.lock().expect("nodes");
            let mut pairs = self.pairs.lock().expect("pairs");
            let mut conns = self.conns.lock().expect("conns");
            self.joining
                .lock()
                .expect("joining")
                .retain(|_, (a, user)| a != account && user != account);
            nodes.retain(|key, n| {
                let mine = mine(&n.owner);
                if mine {
                    removed_keys.insert(*key);
                    if let Some(id) = n.machine_id() {
                        removed_machines.insert(id.to_owned());
                    }
                }
                !mine
            });
            // An id someone else registered since is theirs.
            for id in nodes.values().filter_map(Node::machine_id) {
                removed_machines.remove(id);
            }
            pairs.retain(|(m, c)| !removed_machines.contains(m) && !removed_keys.contains(c));
            let ended: Vec<PublicKey> = conns
                .iter()
                .filter(|(k, c)| removed_keys.contains(k) || mine(&c.owner))
                .map(|(k, _)| *k)
                .collect();
            for key in ended {
                if let Some(conn) = conns.remove(&key) {
                    conn.end(Refusal::ERASED.code, Refusal::ERASED.reason);
                }
            }
        }
        self.pending.lock().expect("pending").retain(|_, p| {
            !removed_keys.contains(&p.client) && !removed_machines.contains(&p.machine_id)
        });
        self.denied
            .lock()
            .expect("denied")
            .retain(|(a, b), _| !removed_keys.contains(a) && !removed_keys.contains(b));
        self.pair_seen
            .lock()
            .expect("pair_seen")
            .retain(|(a, b), _| !removed_keys.contains(a) && !removed_keys.contains(b));
        // Always rewritten: a retry after a failed write finishes the job.
        let saved = self.save_now();
        self.storage.record(store::MESH, &saved);
        saved?;
        Ok(removed_keys.len())
    }

    /// Drops account machine `id` where its machine token no longer stands
    /// (replaced, removed, or its Space detached): its node is forgotten and
    /// its connection ends now. Call it after the directory changed. Whoever
    /// took the id since keeps it. Returns the nodes forgotten.
    pub(crate) fn drop_machine(&self, relay: &Relay, id: &str) -> usize {
        self.drop_owned(
            |owner, token| match owner {
                Owner::Machine { id: m, registrant } if m == id => registrant
                    .strip_prefix("account:")
                    .is_some_and(|account| !relay.machine_token_stands(id, account, token)),
                _ => false,
            },
            Refusal::MACHINE_REVOKED,
        )
    }

    /// Drops `account`'s client nodes whose device `revoked` says is gone.
    /// Call it after the device store changed.
    pub(crate) fn drop_devices(&self, account: &str, revoked: impl Fn(&str) -> bool) {
        self.drop_owned(
            |owner, _| {
                matches!(owner, Owner::Account { account: a, device: Some(d), .. }
                    if a == account && revoked(d))
            },
            Refusal::DEVICE,
        );
    }

    /// Forgets the nodes and ends the connections `gone` picks by their owner
    /// and the hash of their machine token. Returns the nodes forgotten.
    fn drop_owned(&self, gone: impl Fn(&Owner, Option<&str>) -> bool, why: Refusal) -> usize {
        let (mut dropped, mut stored, mut forgotten) = (false, false, 0);
        {
            let mut nodes = self.nodes.lock().expect("nodes");
            let mut conns = self.conns.lock().expect("conns");
            let ended: Vec<PublicKey> = conns
                .iter()
                .filter(|(_, c)| gone(&c.owner, c.token_sha256.as_deref()))
                .map(|(k, _)| *k)
                .collect();
            for key in ended {
                if let Some(conn) = conns.remove(&key) {
                    dropped = true;
                    conn.end(why.code, why.reason);
                }
            }
            nodes.retain(|key, n| {
                if !gone(&n.owner, n.token_sha256.as_deref()) {
                    return true;
                }
                dropped = true;
                stored |= !n.ephemeral;
                // The connection it was replacing is still good.
                let live = conns.get(key).is_some_and(|live| {
                    n.owner = live.owner.clone();
                    n.token_sha256 = live.token_sha256.clone();
                    n.generation = live.generation;
                    n.joining = false;
                    true
                });
                forgotten += usize::from(!live);
                live
            });
        }
        if stored {
            self.dirty.notify_one();
        }
        if dropped {
            self.changed();
        }
        forgotten
    }

    /// Whether a machine is connected as `id` with a static relay token.
    pub(crate) fn static_connected(&self, id: &str) -> bool {
        self.machine_connected(id, |registrant| !is_account(registrant))
    }

    /// Whether `account`'s machine `id` is connected.
    pub(crate) fn account_connected(&self, id: &str, account: &str) -> bool {
        let owner = crate::server::account_registrant(account);
        self.machine_connected(id, |registrant| registrant == owner)
    }

    fn machine_connected(&self, id: &str, by: impl Fn(&str) -> bool) -> bool {
        self.conns.lock().expect("conns").values().any(|c| {
            matches!(&c.owner, Owner::Machine { id: m, registrant } if m == id && by(registrant))
        })
    }

    /// Whether another static token than `registrant` claims machine `id`.
    pub(crate) fn claimed_by_other(&self, relay: &Relay, id: &str, registrant: &str) -> bool {
        claimed_by_other(relay, &self.nodes.lock().expect("nodes"), id, registrant)
    }

    /// The ids of the machines connected as `registrant`.
    pub(crate) fn connected_ids(&self, registrant: &str) -> HashSet<String> {
        connected_ids(&self.conns.lock().expect("conns"), registrant)
            .map(str::to_owned)
            .collect()
    }

    /// Forgets what an offline static machine left under `id` (its node,
    /// pairings and unanswered pairing requests) once an account has
    /// registered that id.
    pub(crate) fn forget_static(&self, relay: &Relay, id: &str) {
        let forgotten = {
            let mut nodes = self.nodes.lock().expect("nodes");
            let mut pairs = self.pairs.lock().expect("pairs");
            if relay.directory.get(id).is_none() {
                return;
            }
            let before = nodes.len() + pairs.len();
            nodes.retain(|_, n| {
                !matches!(&n.owner, Owner::Machine { id: m, registrant }
                    if m == id && !is_account(registrant))
            });
            pairs.retain(|(m, _)| m != id);
            self.pending
                .lock()
                .expect("pending")
                .retain(|_, p| p.machine_id != id);
            before != nodes.len() + pairs.len()
        };
        if forgotten {
            self.dirty.notify_one();
            self.changed();
        }
    }

    /// Forgets the endpoints of every node that has been offline for more
    /// than `days` (0: never), keeping its key registration. Returns how
    /// many nodes lost their endpoints.
    pub fn forget_stale_endpoints(&self, days: u64) -> usize {
        if days == 0 {
            return 0;
        }
        let cutoff = crate::assertion::now_secs().saturating_sub(days.saturating_mul(86_400));
        let live: HashSet<PublicKey> = self.conns.lock().expect("conns").keys().copied().collect();
        let mut nodes = self.nodes.lock().expect("nodes");
        let mut forgotten = 0;
        for n in nodes.values_mut() {
            if !n.endpoints.is_empty() && !live.contains(&n.node_key) && n.last_seen < cutoff {
                n.endpoints.clear();
                forgotten += 1;
            }
        }
        forgotten
    }

    /// Recompute every network map now (the directory or devices changed).
    pub fn changed(&self) {
        self.kick.notify_one();
    }

    /// Asks for a save and waits for the write that covers it: whether it
    /// was written (true when nothing is persisted; false after 10 s).
    pub async fn persist(&self) -> bool {
        if self.path.is_none() {
            return true;
        }
        let asked = self.save_asked.fetch_add(1, Ordering::SeqCst) + 1;
        let mut rx = self.saved.subscribe();
        self.dirty.notify_one();
        let wait = async {
            loop {
                let (done, ok) = *rx.borrow_and_update();
                if done >= asked {
                    return ok;
                }
                if rx.changed().await.is_err() {
                    return false;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .unwrap_or(false)
    }

    /// The registry as compact JSON, encoded under the locks straight from
    /// the live maps (no copy of the nodes).
    fn encode(&self) -> serde_json::Result<Vec<u8>> {
        #[derive(Serialize)]
        struct Out<'a> {
            nodes: Vec<&'a Node>,
            pairs: &'a BTreeSet<(String, PublicKey)>,
        }
        let nodes = self.nodes.lock().expect("nodes");
        let pairs = self.pairs.lock().expect("pairs");
        let paired: HashSet<PublicKey> = pairs.iter().map(|(_, c)| *c).collect();
        serde_json::to_vec(&Out {
            nodes: nodes
                .values()
                .filter(|n| is_stored(n.ephemeral, &n.owner, paired.contains(&n.node_key)))
                .collect(),
            pairs: &pairs,
        })
    }

    /// Notes a change to only `last_seen`: written within
    /// [`LAST_SEEN_SAVE_EVERY`], with the next full write, or at shutdown.
    fn touched(&self) {
        self.stale.store(true, Ordering::Relaxed);
    }

    /// Writes the registry if only `last_seen` changed since the last write
    /// (blocking; at shutdown). Returns whether a write was due.
    pub fn flush_last_seen(&self) -> bool {
        if self.path.is_none() || !self.stale.swap(false, Ordering::Relaxed) {
            return false;
        }
        let written = self.save_now();
        self.storage.record(store::MESH, &written);
        if written.is_err() {
            self.stale.store(true, Ordering::Relaxed);
        }
        true
    }

    /// Writes the registry now (blocking).
    fn save_now(&self) -> std::io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let _writing = self.writing.lock().expect("writing");
        let json = self.encode().map_err(std::io::Error::other)?;
        crate::assertion::write_private(path, &json)
    }

    /// Closes every node's connection (they reconnect on their own; a
    /// shutdown, or a test standing in for a crash).
    pub fn disconnect_all(&self) {
        for (_, conn) in self.conns.lock().expect("conns").drain() {
            conn.end(Refusal::DRAINING.code, Refusal::DRAINING.reason);
        }
    }

    /// Nodes connected right now.
    pub fn connected(&self) -> usize {
        self.conns.lock().expect("conns").len()
    }

    /// Decides whether a refusal of `node` at `now` is logged: the first
    /// one, then a summary every [`LIMITED_LOG_INTERVAL`].
    fn limited_log(&self, node: &PublicKey, now: Instant) -> LimitedLog {
        let mut logs = self.limited_logs.lock().expect("limited_logs");
        if logs.len() > 4096 {
            logs.retain(|_, (at, _)| now.saturating_duration_since(*at) < LIMITED_LOG_INTERVAL);
        }
        match logs.get_mut(node) {
            None => {
                logs.insert(*node, (now, 0));
                LimitedLog::First
            }
            Some((at, n)) if now.saturating_duration_since(*at) >= LIMITED_LOG_INTERVAL => {
                let seen = std::mem::take(n);
                *at = now;
                if seen == 0 {
                    LimitedLog::First
                } else {
                    LimitedLog::Summary(seen)
                }
            }
            Some((_, n)) => {
                *n += 1;
                LimitedLog::Quiet
            }
        }
    }

    /// Mesh coordinator metrics in Prometheus text format (no per-node labels).
    pub(crate) fn metrics(&self) -> String {
        let recompute_secs = self.recompute_last_us.load(Ordering::Relaxed) as f64 / 1_000_000.0;
        format!(
            "# HELP cua_relay_reconnect_rejected_total Mesh connects refused because the node or its account connected too often.\n\
             # TYPE cua_relay_reconnect_rejected_total counter\n\
             cua_relay_reconnect_rejected_total {}\n\
             # HELP cua_relay_mesh_recompute_duration_seconds Duration of the last mesh network map recomputation.\n\
             # TYPE cua_relay_mesh_recompute_duration_seconds gauge\n\
             cua_relay_mesh_recompute_duration_seconds {recompute_secs:.6}\n\
             # HELP cua_relay_mesh_netmap_deferred_total Mesh network maps deferred for retry because the outbound queue was full or the traffic count was being saved.\n\
             # TYPE cua_relay_mesh_netmap_deferred_total counter\n\
             cua_relay_mesh_netmap_deferred_total {}\n\
             # HELP cua_relay_mesh_netmap_held_total Changed mesh network maps that had to wait because their account's changed too much or the monthly cap is reached.\n\
             # TYPE cua_relay_mesh_netmap_held_total counter\n\
             cua_relay_mesh_netmap_held_total {}\n",
            self.reconnects_limited.load(Ordering::Relaxed),
            self.netmap_deferred.load(Ordering::Relaxed),
            self.netmap_held.load(Ordering::Relaxed),
        )
    }

    /// Removes `generation` from `conns` (if still current) and either hands
    /// `node.generation` back to a surviving live connection (when a newer
    /// session aborted before `conns.insert`), drops a non-persisted node, or
    /// refreshes `last_seen`. Holds `nodes` -> `pairs` -> `conns` in canonical
    /// order so a concurrent reconnect cannot have its `Node` removed out from
    /// under it. Returns whether a persisted node's `last_seen` was updated.
    fn release_node(
        &self,
        node_key: &PublicKey,
        owner: &Owner,
        ephemeral: bool,
        generation: u64,
    ) -> bool {
        let mut nodes = self.nodes.lock().expect("nodes");
        let pairs = self.pairs.lock().expect("pairs");
        let mut conns = self.conns.lock().expect("conns");
        if conns
            .get(node_key)
            .is_some_and(|c| c.generation == generation)
        {
            conns.remove(node_key);
        }
        let Some(node) = nodes.get_mut(node_key) else {
            return false;
        };
        if node.generation != generation {
            return false;
        }
        if let Some(live) = conns.get(node_key) {
            node.generation = live.generation;
            node.owner = live.owner.clone();
            node.token_sha256 = live.token_sha256.clone();
            node.joining = false;
            return false;
        }
        let paired = *owner == Owner::Static && pairs.iter().any(|(_, c)| c == node_key);
        let stored = is_stored(node.ephemeral, &node.owner, paired);
        let forget = !is_stored(ephemeral, owner, paired);
        if forget {
            nodes.remove(node_key);
            false
        } else {
            node.joining = false;
            node.last_seen = crate::assertion::now_secs();
            stored
        }
    }

    /// Notes a connect by `node` at `now`, or says how many seconds it must
    /// wait: more than [`MAX_CONNECTS_PER_WINDOW`] connects in
    /// [`CONNECT_WINDOW`] are refused (and not counted, so the wait ends).
    fn admit(&self, node: &PublicKey, now: Instant) -> Result<(), u64> {
        let mut connects = self.connects.lock().expect("connects");
        self.count_limited(connects.admit(node, MAX_CONNECTS_PER_WINDOW, now))
    }

    /// [`MeshState::admit`] for all of `account`'s clients together: a new
    /// key for every connect does not get around it.
    fn admit_account(&self, account: &str, now: Instant) -> Result<(), u64> {
        let mut connects = self.account_connects.lock().expect("account connects");
        self.count_limited(connects.admit(account, MAX_ACCOUNT_CONNECTS_PER_WINDOW, now))
    }

    fn count_limited(&self, admitted: Result<(), u64>) -> Result<(), u64> {
        if admitted.is_err() {
            self.reconnects_limited.fetch_add(1, Ordering::Relaxed);
        }
        admitted
    }

    /// Holds a pairing request until `machine_key` answers it: its id, or why
    /// there is no room for it.
    fn hold_pair(&self, pair: PendingPair, now: Instant) -> Result<String, &'static str> {
        let mut pending = self.pending.lock().expect("pending");
        pending.retain(|_, p| p.expires > now);
        let of_node = pending.values().filter(|p| p.client == pair.client);
        let of_source = pending.values().filter(|p| p.source == pair.source);
        if of_node.count() >= MAX_PENDING_PAIRS_PER_NODE
            || of_source.count() >= MAX_PENDING_PAIRS_PER_SOURCE
        {
            return Err("too many pairing requests from this client; try again later");
        }
        if pending.len() >= MAX_PENDING_PAIRS {
            return Err("too many pairing requests");
        }
        let id = hex::encode(rand::random::<[u8; 12]>());
        pending.insert(id.clone(), pair);
        Ok(id)
    }

    /// Takes the pairing request node `machine_key`, connected as machine
    /// `machine_id`, answers. Any other node's answer, or a late one, leaves
    /// it where it is.
    fn take_pair(
        &self,
        request_id: &str,
        machine_id: &str,
        machine_key: &PublicKey,
        now: Instant,
    ) -> Option<PendingPair> {
        let mut pending = self.pending.lock().expect("pending");
        pending.get(request_id).filter(|p| {
            p.machine_id == machine_id && p.machine_key == *machine_key && p.expires > now
        })?;
        pending.remove(request_id)
    }
}

/// When each key was admitted within the last [`CONNECT_WINDOW`].
struct Recent<K>(HashMap<K, VecDeque<Instant>>);

impl<K> Default for Recent<K> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<K: Eq + std::hash::Hash> Recent<K> {
    /// Notes one more for `key` at `now`, or says how many seconds it must
    /// wait: past `limit` in the window it is refused, and not counted.
    fn admit<Q>(&mut self, key: &Q, limit: usize, now: Instant) -> Result<(), u64>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + std::hash::Hash + ToOwned<Owned = K> + ?Sized,
    {
        if self.0.len() > 4096 {
            self.0.retain(|_, t| {
                t.back()
                    .is_some_and(|b| now.saturating_duration_since(*b) < CONNECT_WINDOW)
            });
        }
        let times = self.0.entry(key.to_owned()).or_default();
        while times
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= CONNECT_WINDOW)
        {
            times.pop_front();
        }
        if times.len() >= limit {
            let oldest = times.front().copied().unwrap_or(now);
            let wait = CONNECT_WINDOW.saturating_sub(now.saturating_duration_since(oldest));
            return Err(wait.as_secs() + 1);
        }
        times.push_back(now);
        Ok(())
    }
}

/// Keeps the [`MAX_CLIENTS_PER_ACCOUNT`] client nodes of each account seen
/// last (a registry written before there was a limit may hold more).
fn trim_accounts(nodes: &mut HashMap<PublicKey, Node>) {
    let mut clients: HashMap<&str, Vec<(u64, PublicKey)>> = HashMap::new();
    for (key, n) in nodes.iter() {
        if let Owner::Account { account, .. } = &n.owner {
            clients
                .entry(account)
                .or_default()
                .push((n.last_seen, *key));
        }
    }
    let mut surplus = Vec::new();
    for mut of_account in clients.into_values() {
        of_account.sort_unstable_by(|a, b| b.cmp(a));
        surplus.extend(of_account.into_iter().skip(MAX_CLIENTS_PER_ACCOUNT));
    }
    for (_, key) in surplus {
        nodes.remove(&key);
    }
}

/// A close frame with one of the [`proto`] codes and a reason.
fn close(code: u16, reason: &str) -> Message {
    Message::Close(Some(CloseFrame {
        code,
        reason: reason.to_owned().into(),
    }))
}

/// Starts the background tasks: map recomputation and registry saving.
pub fn spawn(relay: &Relay) {
    let r = relay.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = r.mesh.kick.notified() => {}
            }
            // Off the async workers: a pass reads stores that may wait on
            // the disk and grows with connections x nodes (CUA-2323).
            let relay = r.clone();
            if let Err(e) = tokio::task::spawn_blocking(move || recompute(&relay)).await {
                tracing::error!(error = %e, "mesh map recomputation failed");
            }
            // Changes that came in meanwhile (a reconnecting fleet sends
            // several a second) are folded into the next pass.
            tokio::time::sleep(RECOMPUTE_GAP).await;
        }
    });
    let r = relay.clone();
    tokio::spawn(async move {
        let mut backoff = Duration::from_secs(1);
        let mut last_seen = tokio::time::interval(LAST_SEEN_SAVE_EVERY);
        last_seen.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        last_seen.tick().await; // the first tick is immediate
        loop {
            tokio::select! {
                () = r.mesh.dirty.notified() => {
                    // Coalesce bursts (new nodes, pairings) into one write.
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                _ = last_seen.tick() => {
                    if !r.mesh.stale.load(Ordering::Relaxed) {
                        continue;
                    }
                }
            }
            // This write carries every `last_seen` noted so far.
            r.mesh.stale.store(false, Ordering::Relaxed);
            let asked = r.mesh.save_asked.load(Ordering::SeqCst);
            let mesh = r.mesh.clone();
            let written = tokio::task::spawn_blocking(move || mesh.save_now())
                .await
                .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())));
            if r.mesh.path.is_some() {
                r.mesh.storage.record(store::MESH, &written);
            }
            let ok = written.is_ok();
            r.mesh.saved.send_replace((asked, ok));
            if ok {
                backoff = Duration::from_secs(1);
            } else {
                // Still dirty: try again, less often while it keeps failing.
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(30));
                r.mesh.dirty.notify_one();
            }
        }
    });
}

/// The record of machine `id` if `registrant` is the account that owns it
/// now. The id may have been removed by the account a node joined for and
/// registered by another since: such a node has no record.
fn owned_record<'r>(
    records: &'r HashMap<String, crate::directory::MachineRecord>,
    id: &str,
    registrant: &str,
) -> Option<&'r crate::directory::MachineRecord> {
    records
        .get(id)
        .filter(|r| registrant.strip_prefix("account:") == Some(r.owner.id.as_str()))
}

/// Indexed snapshot of everything one recomputation pass reads from the rest of
/// the relay, taken once per store (one lock per table) instead of once per
/// `(connection, peer)` pair: with thousands of connections, tens of thousands
/// of known nodes and cached organization/team entries, scanning every node per
/// connection and locking stores per pair made a single pass take tens of
/// seconds (CUA-2323, #6041).
struct MapInputs<'a> {
    /// When device enrollment is active: `(enrolled_device_ids, in_grace)`.
    /// `None` when enrollment is off (every account client device is ok).
    enrollment: Option<(HashSet<String>, bool)>,
    /// Per account machine id: its directory record. Removed machines and
    /// detached Spaces have none.
    records: HashMap<String, crate::directory::MachineRecord>,
    use_org: bool,
    team_only_sharing: bool,
    org: crate::org_access::OrgSnapshot,
    teams: crate::teams::TeamsSnapshot,
    clients_by_account: HashMap<&'a str, Vec<PublicKey>>,
    clients_by_user: HashMap<&'a str, Vec<PublicKey>>,
    clients_by_email_lower: HashMap<String, Vec<PublicKey>>,
    machines_by_id: HashMap<&'a str, Vec<PublicKey>>,
    machines_by_owner: HashMap<&'a str, Vec<PublicKey>>,
    /// Lowercased `allow` and `viewers` entries of sharing account machines.
    machines_by_share_key: HashMap<String, Vec<PublicKey>>,
    /// Account host machines (`host.is_none()`), keyed by `registrant`.
    gang_machines_by_registrant: HashMap<&'a str, Vec<PublicKey>>,
    pairs_by_machine: HashMap<&'a str, Vec<PublicKey>>,
    pairs_by_client: HashMap<PublicKey, Vec<&'a str>>,
}

impl<'a> MapInputs<'a> {
    fn gather(
        relay: &Relay,
        nodes: &'a HashMap<PublicKey, Node>,
        pairs: &'a BTreeSet<(String, PublicKey)>,
    ) -> Self {
        let now = crate::assertion::now_secs();
        let enrollment = (relay.config.device_enrollment && relay.config.oidc.is_some())
            .then(|| relay.devices.enrolled_snapshot(now));

        let mut machine_ids = Vec::new();
        let mut clients_by_account: HashMap<&'a str, Vec<PublicKey>> = HashMap::new();
        let mut clients_by_user: HashMap<&'a str, Vec<PublicKey>> = HashMap::new();
        let mut clients_by_email_lower: HashMap<String, Vec<PublicKey>> = HashMap::new();
        let mut machines_by_id: HashMap<&'a str, Vec<PublicKey>> = HashMap::new();

        for n in nodes.values() {
            match (&n.owner, n.kind) {
                (Owner::Machine { id, registrant }, NodeKind::Machine) => {
                    machines_by_id
                        .entry(id.as_str())
                        .or_default()
                        .push(n.node_key);
                    if is_account(registrant) {
                        machine_ids.push(id.as_str());
                    }
                }
                (
                    Owner::Account {
                        user,
                        account,
                        email,
                        ..
                    },
                    NodeKind::Client,
                ) => {
                    clients_by_account
                        .entry(account.as_str())
                        .or_default()
                        .push(n.node_key);
                    clients_by_user
                        .entry(user.as_str())
                        .or_default()
                        .push(n.node_key);
                    if let Some(e) = email.as_deref().filter(|e| !e.is_empty()) {
                        clients_by_email_lower
                            .entry(e.to_ascii_lowercase())
                            .or_default()
                            .push(n.node_key);
                    }
                }
                _ => {}
            }
        }

        let records = if machine_ids.is_empty() {
            HashMap::new()
        } else {
            relay.directory.get_attached(machine_ids)
        };

        let mut machines_by_owner: HashMap<&'a str, Vec<PublicKey>> = HashMap::new();
        let mut machines_by_share_key: HashMap<String, Vec<PublicKey>> = HashMap::new();
        let mut gang_machines_by_registrant: HashMap<&'a str, Vec<PublicKey>> = HashMap::new();
        for n in nodes.values() {
            let (Owner::Machine { id, registrant }, NodeKind::Machine) = (&n.owner, n.kind) else {
                continue;
            };
            let Some(r) = owned_record(&records, id, registrant) else {
                continue;
            };
            if r.host.is_none() {
                gang_machines_by_registrant
                    .entry(registrant.as_str())
                    .or_default()
                    .push(n.node_key);
            }
            if r.sharing {
                if let Some(owner) = registrant.strip_prefix("account:") {
                    machines_by_owner.entry(owner).or_default().push(n.node_key);
                }
                for entry in r.allow.iter().chain(&r.viewers) {
                    machines_by_share_key
                        .entry(entry.to_ascii_lowercase())
                        .or_default()
                        .push(n.node_key);
                }
            }
        }

        let mut pairs_by_machine: HashMap<&'a str, Vec<PublicKey>> = HashMap::new();
        let mut pairs_by_client: HashMap<PublicKey, Vec<&'a str>> = HashMap::new();
        for (machine_id, client_key) in pairs {
            pairs_by_machine
                .entry(machine_id.as_str())
                .or_default()
                .push(*client_key);
            pairs_by_client
                .entry(*client_key)
                .or_default()
                .push(machine_id.as_str());
        }

        let use_org = relay.org.source() == crate::org_access::TeamsSource::Org;
        let team_only_sharing = relay.org.team_only_sharing();
        let org = if use_org || team_only_sharing {
            relay.org.mesh_snapshot(
                use_org,
                team_only_sharing,
                |machine| records.contains_key(machine),
                |user| clients_by_user.contains_key(user),
            )
        } else {
            crate::org_access::OrgSnapshot::default()
        };
        let teams = if use_org {
            crate::teams::TeamsSnapshot::default()
        } else {
            relay.teams.mesh_snapshot()
        };

        Self {
            enrollment,
            records,
            use_org,
            team_only_sharing,
            org,
            teams,
            clients_by_account,
            clients_by_user,
            clients_by_email_lower,
            machines_by_id,
            machines_by_owner,
            machines_by_share_key,
            gang_machines_by_registrant,
            pairs_by_machine,
            pairs_by_client,
        }
    }

    fn device_ok(&self, node: &Node) -> bool {
        let Owner::Account { device, .. } = &node.owner else {
            return true;
        };
        let Some((enrolled, in_grace)) = &self.enrollment else {
            return true;
        };
        match device {
            Some(d) => enrolled.contains(d),
            None => *in_grace,
        }
    }

    fn record(&self, id: &str, registrant: &str) -> Option<&crate::directory::MachineRecord> {
        owned_record(&self.records, id, registrant)
    }

    /// `who`'s role on `record` for the mesh, matching
    /// [`Relay::machine_role`] and team/org device approval rules using only
    /// the snapshotted tables (no locks).
    fn mesh_role(
        &self,
        record: &crate::directory::MachineRecord,
        who: &Identity,
        device: Option<&str>,
    ) -> Option<crate::directory::Role> {
        if let Some(role) = record.role_of(who) {
            let outside = role != crate::directory::Role::Owner
                && self.team_only_sharing
                && self
                    .org
                    .share_allowed(&record.owner.id, &crate::team_sharing::who_keys(who))
                    == Some(false);
            if !outside {
                return Some(role);
            }
        }
        if self.use_org {
            let orgs = self.org.org_roles(&who.user, &record.owner.id, &record.id);
            if orgs.is_empty() {
                return None;
            }
            let role = if orgs.iter().all(|(_, viewer)| *viewer) {
                crate::directory::Role::Viewer
            } else {
                crate::directory::Role::Shared
            };
            if self.enrollment.is_none()
                || device.is_some_and(|d| self.org.device_approved(&who.user, &orgs, d))
            {
                Some(role)
            } else {
                None
            }
        } else {
            let teams = self
                .teams
                .teams_for(&record.id, &record.owner.id, &who.account);
            if teams.is_empty() {
                return None;
            }
            if self.enrollment.is_none()
                || device.is_some_and(|d| self.teams.device_approved_any(&teams, &who.account, d))
            {
                Some(crate::directory::Role::Shared)
            } else {
                None
            }
        }
    }
}

/// The peers `node` may talk to.
fn peers_for(
    inputs: &MapInputs<'_>,
    node: &Node,
    nodes: &HashMap<PublicKey, Node>,
    online: &HashSet<PublicKey>,
    pairs: &BTreeSet<(String, PublicKey)>,
) -> Vec<PeerInfo> {
    let mut out = Vec::new();
    match (&node.owner, node.kind) {
        (Owner::Machine { id, registrant }, NodeKind::Machine) => {
            let record = inputs.record(id, registrant);
            let mut candidates: Vec<PublicKey> = Vec::new();
            if let Some(r) = record {
                if r.sharing {
                    if let Some(keys) = inputs.clients_by_account.get(r.owner.id.as_str()) {
                        candidates.extend_from_slice(keys);
                    }
                    for entry in r.allow.iter().chain(&r.viewers) {
                        if let Some(keys) = inputs.clients_by_account.get(entry.as_str()) {
                            candidates.extend_from_slice(keys);
                        }
                        if let Some(keys) = inputs.clients_by_user.get(entry.as_str()) {
                            candidates.extend_from_slice(keys);
                        }
                        if !entry.is_empty() {
                            if let Some(keys) = inputs
                                .clients_by_email_lower
                                .get(&entry.to_ascii_lowercase())
                            {
                                candidates.extend_from_slice(keys);
                            }
                        }
                    }
                    if inputs.use_org {
                        for sub in inputs.org.subs_for_machine(&r.id) {
                            if let Some(keys) = inputs.clients_by_user.get(sub) {
                                candidates.extend_from_slice(keys);
                            }
                        }
                    } else {
                        for account in inputs.teams.accounts_for_machine(&r.id, &r.owner.id) {
                            if let Some(keys) = inputs.clients_by_account.get(account) {
                                candidates.extend_from_slice(keys);
                            }
                        }
                    }
                    candidates.sort_unstable();
                    candidates.dedup();
                    for key in candidates {
                        let Some(c) = nodes.get(&key) else {
                            continue;
                        };
                        if c.kind != NodeKind::Client || !inputs.device_ok(c) {
                            continue;
                        }
                        let Some(who) = c.identity() else {
                            continue;
                        };
                        let device = match &c.owner {
                            Owner::Account { device, .. } => device.as_deref(),
                            _ => None,
                        };
                        if let Some(role) = inputs.mesh_role(r, &who, device) {
                            out.push(c.info(
                                online.contains(&c.node_key),
                                Some(Grant {
                                    user: who.user,
                                    account: who.account,
                                    email: who.email,
                                    name: who.name.as_deref().map(short_name),
                                    role: role.as_str().to_owned(),
                                    device: device.map(str::to_owned),
                                }),
                            ));
                        }
                    }
                }
            } else if !is_account(registrant) {
                // Pairings are a static machine's: an account machine
                // without a record reaches nobody.
                let keys = inputs.pairs_by_machine.get(id.as_str());
                for key in keys.into_iter().flatten() {
                    if let Some(c) = nodes.get(key) {
                        if c.kind == NodeKind::Client {
                            out.push(c.info(online.contains(&c.node_key), None));
                        }
                    }
                }
            }
            // The account's other machines (CUA-1783): its own hosts reach
            // each other (a gang's rank traffic), never another account's,
            // never a static machine, and never a Space a host provides.
            if let Some(r) = record.filter(|r| r.host.is_none()) {
                if let Some(peers) = inputs.gang_machines_by_registrant.get(registrant.as_str()) {
                    for key in peers {
                        if *key == node.node_key {
                            continue;
                        }
                        let Some(m) = nodes.get(key) else {
                            continue;
                        };
                        let Owner::Machine {
                            id: other,
                            registrant: theirs,
                        } = &m.owner
                        else {
                            continue;
                        };
                        if theirs != registrant || other == id {
                            continue;
                        }
                        let Some(o) = inputs.record(other, theirs) else {
                            continue;
                        };
                        if o.owner.id != r.owner.id || o.host.is_some() {
                            continue;
                        }
                        out.push(m.info(
                            online.contains(&m.node_key),
                            Some(Grant {
                                user: r.owner.id.clone(),
                                account: r.owner.id.clone(),
                                email: r.owner.email.clone(),
                                name: Some(o.name.clone()),
                                role: proto::ROLE_MACHINE.to_owned(),
                                device: None,
                            }),
                        ));
                    }
                }
            }
        }
        (_, NodeKind::Client) => {
            let who = node.identity();
            let device_ok = who.is_none() || inputs.device_ok(node);
            let device = match &node.owner {
                Owner::Account { device, .. } => device.as_deref(),
                _ => None,
            };
            let mut candidates: Vec<PublicKey> = Vec::new();
            if let Some(machine_ids) = inputs.pairs_by_client.get(&node.node_key) {
                for machine_id in machine_ids {
                    if let Some(keys) = inputs.machines_by_id.get(*machine_id) {
                        candidates.extend_from_slice(keys);
                    }
                }
            }
            if device_ok {
                if let Some(who) = &who {
                    if let Some(keys) = inputs.machines_by_owner.get(who.account.as_str()) {
                        candidates.extend_from_slice(keys);
                    }
                    if let Some(keys) = inputs
                        .machines_by_share_key
                        .get(&who.account.to_ascii_lowercase())
                    {
                        candidates.extend_from_slice(keys);
                    }
                    if who.user != who.account {
                        if let Some(keys) = inputs
                            .machines_by_share_key
                            .get(&who.user.to_ascii_lowercase())
                        {
                            candidates.extend_from_slice(keys);
                        }
                    }
                    if let Some(email) = who.email.as_deref().filter(|e| !e.is_empty()) {
                        if let Some(keys) = inputs
                            .machines_by_share_key
                            .get(&email.to_ascii_lowercase())
                        {
                            candidates.extend_from_slice(keys);
                        }
                    }
                    if inputs.use_org {
                        for mid in inputs.org.machines_for_sub(&who.user) {
                            if let Some(keys) = inputs.machines_by_id.get(mid) {
                                candidates.extend_from_slice(keys);
                            }
                        }
                    } else {
                        for mid in inputs.teams.machines_for_account(&who.account) {
                            if let Some(keys) = inputs.machines_by_id.get(mid) {
                                candidates.extend_from_slice(keys);
                            }
                        }
                    }
                }
            }
            candidates.sort_unstable();
            candidates.dedup();
            for key in candidates {
                let Some(m) = nodes.get(&key) else {
                    continue;
                };
                if m.kind != NodeKind::Machine {
                    continue;
                }
                let Owner::Machine { id, registrant } = &m.owner else {
                    continue;
                };
                let allowed = if is_account(registrant) {
                    device_ok
                        && who.as_ref().is_some_and(|who| {
                            inputs.record(id, registrant).is_some_and(|r| {
                                r.sharing && inputs.mesh_role(r, who, device).is_some()
                            })
                        })
                } else {
                    pairs.contains(&(id.clone(), node.node_key))
                };
                if allowed {
                    out.push(m.info(online.contains(&m.node_key), None));
                }
            }
        }
        _ => {}
    }
    out.sort_by_key(|p| p.node_key);
    out
}

/// What came of one connection's new network map.
enum Delivered {
    /// The node has it already.
    Same,
    Sent(fair::Map),
    /// There was no room for it just now.
    Deferred,
    /// It waits for its turn ([`fair`]) or for the budget.
    Held,
}

/// What one connection's entry in the table is updated with.
struct MapUpdate {
    key: PublicKey,
    generation: u64,
    /// Or why the connection is cut.
    outcome: Result<Delivered, (u16, &'static str)>,
}

/// Queues the network map `peers` on `tx` if it says anything else than
/// `sent`, the last one queued there, and may be sent now. `shared`: whether
/// the node is of an account, among others on this relay.
///
/// A map is written out only once it is paid for, and the ledger is locked
/// only to look something up in it: neither a large map nor one that has to
/// wait holds up a map that takes access away.
fn deliver_netmap(
    relay: &Relay,
    tx: &mpsc::Sender<Message>,
    queued: &Arc<Queued>,
    sent: Option<&fair::Map>,
    mut map: fair::Map,
    mut peers: Vec<PeerInfo>,
    shared: bool,
) -> Delivered {
    let budget = &relay.budget;
    let now = budget.clock().now();
    let ledger = || relay.mesh.fair.lock().expect("fair");
    let mut reserve = None;
    loop {
        let Some(change) = map.change_since(sent) else {
            return Delivered::Same;
        };
        let judged = ledger().judge(map, change, sent, reserve, now);
        let Some(granted) = judged else {
            return Delivered::Held;
        };
        let Ok(slot) = tx.try_reserve() else {
            return if tx.is_closed() {
                Delivered::Same
            } else {
                Delivered::Deferred
            };
        };
        let Some(waiting) = queued.netmap() else {
            return Delivered::Deferred;
        };
        if peers.len() != granted.map.len() {
            peers.retain(|p| granted.map.has(&p.node_key));
        }
        if !peers.is_empty() {
            let class = match reserve {
                None => Class::Data,
                Some(_) if granted.urgent => Class::Revocation,
                Some(_) => Class::Map,
            };
            match budget.try_reserve(class, netmap_at_most(&peers)) {
                Ok(paid) => {
                    #[cfg(test)]
                    relay.mesh.note_written();
                    let json = serde_json::to_string(&ServerMsg::Netmap { peers });
                    let json = json.expect("netmap json");
                    budget.settle(paid, json.len());
                    ledger().charge(&granted, egress::wire_bytes(json.len()), reserve, now);
                    slot.send(waiting.text(json));
                    return Delivered::Sent(granted.map);
                }
                Err(egress::Refusal::LimitReached { period, .. }) if reserve.is_none() => {
                    reserve = Some(fair::Reserve {
                        period,
                        bytes: budget.reserve_bytes(),
                        shared,
                    });
                    map = granted.map;
                    continue;
                }
                Err(egress::Refusal::Claiming) if !(granted.urgent && budget.claims_fail()) => {
                    return Delivered::Deferred;
                }
                Err(_) if !granted.urgent => return Delivered::Held,
                // Who is left cannot be said: not even the reserve has room,
                // or the disk takes no claims. A node that may have lost a
                // peer is told that it has none.
                Err(_) => {}
            }
        }
        let none = ServerMsg::Netmap { peers: Vec::new() };
        slot.send(waiting.text(serde_json::to_string(&none).expect("netmap json")));
        return Delivered::Sent(granted.map.emptied());
    }
}

/// The most the network map `peers` can take as JSON, without writing it.
fn netmap_at_most(peers: &[PeerInfo]) -> usize {
    const MAP: usize = r#"{"type":"netmap","peers":[]}"#.len();
    // Every field, with the longest value of those of no more than so many.
    const PEER: usize = concat!(
        r#"{"node_key":"","disco_key":"","quic_pin":"","kind":"machine","machine_id":"","#,
        r#""name":"","endpoints":[],"online":false,"version":4294967295,"grant":{"user":"","#,
        r#""account":"","email":"","name":"","role":"","device":""}},"#
    )
    .len();
    const KEY: usize = 44;
    const V4: usize = r#""255.255.255.255:65535","#.len();
    const V6: usize = r#""[ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff%4294967295]:65535","#.len();
    let string = |s: &str| -> usize {
        let escaped = |b| match b {
            b'"' | b'\\' => 2,
            0..=0x1f => 6,
            _ => 1,
        };
        s.bytes().map(escaped).sum()
    };
    let maybe = |s: &Option<String>| s.as_deref().map_or(0, string);
    let peer = |p: &PeerInfo| {
        // Named, so that a field added to either type is not forgotten here.
        let PeerInfo {
            node_key: _,
            disco_key: _,
            quic_pin,
            kind: _,
            machine_id,
            name,
            endpoints,
            online: _,
            version: _,
            grant,
        } = p;
        let endpoints = endpoints.iter().map(|e| if e.is_ipv4() { V4 } else { V6 });
        let grant = grant.as_ref().map_or(0, |g| {
            let Grant {
                user,
                account,
                email,
                name,
                role,
                device,
            } = g;
            string(user)
                + string(account)
                + maybe(email)
                + maybe(name)
                + string(role)
                + maybe(device)
        });
        PEER + 2 * KEY
            + string(quic_pin)
            + maybe(machine_id)
            + string(name)
            + endpoints.sum::<usize>()
            + grant
    };
    MAP + peers.iter().map(peer).sum::<usize>()
}

/// Recomputes every connection's network map and sends the ones that
/// changed.
///
/// Blocking: it snapshots the relay's stores and runs indexed peer resolution
/// on the blocking pool. The connection table is locked only to take a
/// snapshot and to note the result, never while maps are computed and sent:
/// every relayed packet looks its destination up in that table (CUA-2323).
fn recompute(relay: &Relay) {
    recompute_at(relay, Instant::now());
}

fn recompute_at(relay: &Relay, session_now: Instant) {
    let started = Instant::now();
    let mesh = &relay.mesh;
    // Snapshot `conns` before `nodes`: `session` always inserts into `nodes`
    // before `conns`, so any connection seen here already has its node entry
    // in the `nodes` snapshot, and an empty table skips cloning everything.
    let (online, conns): (HashSet<PublicKey>, Vec<_>) = {
        let conns = mesh.conns.lock().expect("conns");
        (
            conns.keys().copied().collect(),
            conns
                .iter()
                .map(|(k, c)| {
                    let queue = (c.tx.clone(), c.queued.clone());
                    let (allowed, netmap) = (c.allowed.clone(), c.netmap.clone());
                    (*k, c.generation, c.since, allowed, queue, netmap)
                })
                .collect(),
        )
    };
    let conn_count = conns.len();
    let mut node_count = 0usize;
    if !conns.is_empty() {
        let nodes = mesh.nodes.lock().expect("nodes").clone();
        node_count = nodes.len();
        let pairs = mesh.pairs.lock().expect("pairs").clone();
        let denied = {
            let mut d = mesh.denied.lock().expect("denied");
            let now = Instant::now();
            d.retain(|_, until| *until > now);
            d.clone()
        };
        let inputs = MapInputs::gather(relay, &nodes, &pairs);
        let accounts: HashMap<PublicKey, u64> = nodes
            .iter()
            .filter_map(|(k, n)| Some((*k, mesh.hashes.account(&n.owner.registrant()?))))
            .collect();
        let of = |key: &PublicKey| accounts.get(key).copied();
        let mut updates = Vec::with_capacity(conn_count);
        for (key, generation, since, allowed, (tx, queued), sent) in conns {
            let Some(node) = nodes.get(&key) else {
                continue;
            };
            let mut update = |outcome| {
                updates.push(MapUpdate {
                    key,
                    generation,
                    outcome,
                })
            };
            if matches!(node.owner, Owner::Account { .. }) {
                if !inputs.device_ok(node) {
                    allowed.write().expect("allowed").clear();
                    update(Err((Refusal::DEVICE.code, Refusal::DEVICE.reason)));
                    continue;
                }
                if session_now.saturating_duration_since(since) > MAX_ACCOUNT_SESSION {
                    allowed.write().expect("allowed").clear();
                    update(Err((
                        proto::CLOSE_SESSION_MAX,
                        "the session reached its maximum age: reconnect with a fresh token",
                    )));
                    continue;
                }
            }
            let mut peers = peers_for(&inputs, node, &nodes, &online, &pairs);
            // A peer whose new session an enforced plan refused is left out of
            // the machine's map for a while: the machine drops it (no WireGuard
            // session, no relayed packets) and the peer is told the plan's
            // limit nowhere else, so the same rule holds for a modified client.
            peers.retain(|p| !denied.contains_key(&(key, p.node_key)));
            *allowed.write().expect("allowed") = peers.iter().map(|p| p.node_key).collect();
            let map = mesh.hashes.map(of(&key), &peers, of);
            let shared = match &node.owner {
                Owner::Machine { registrant, .. } => is_account(registrant),
                Owner::Account { .. } => true,
                Owner::Static => false,
            };
            let sent = sent.as_deref();
            update(Ok(deliver_netmap(
                relay, &tx, &queued, sent, map, peers, shared,
            )));
        }
        let (mut deferred, mut held) = (0u64, 0u64);
        let mut newly_deferred = false;
        {
            let mut conns = mesh.conns.lock().expect("conns");
            for u in updates {
                // A connection that was replaced meanwhile gets its own map on
                // the next pass.
                let Some(conn) = conns
                    .get_mut(&u.key)
                    .filter(|c| c.generation == u.generation)
                else {
                    continue;
                };
                match u.outcome {
                    Ok(delivered) => {
                        let now_deferred = matches!(delivered, Delivered::Deferred);
                        let now_held = matches!(delivered, Delivered::Held);
                        deferred += u64::from(now_deferred);
                        newly_deferred |= now_deferred && !conn.netmap_deferred;
                        held += u64::from(now_held && !conn.netmap_held);
                        conn.netmap_deferred = now_deferred;
                        conn.netmap_held = now_held;
                        if let Delivered::Sent(map) = delivered {
                            conn.netmap = Some(Arc::new(map));
                        }
                    }
                    Err((code, reason)) => {
                        if let Some(conn) = conns.remove(&u.key) {
                            conn.end(code, reason);
                        }
                    }
                }
            }
        }
        if deferred > 0 {
            mesh.netmap_deferred.fetch_add(deferred, Ordering::Relaxed);
        }
        if held > 0 {
            mesh.netmap_held.fetch_add(held, Ordering::Relaxed);
        }
        if newly_deferred {
            mesh.changed();
        }
    }
    let now = Instant::now();
    mesh.pending
        .lock()
        .expect("pending")
        .retain(|_, p| p.expires > now);
    mesh.pair_seen
        .lock()
        .expect("pair seen")
        .retain(|_, t| now.saturating_duration_since(*t) < PAIR_FORGET);
    let elapsed = started.elapsed();
    mesh.recompute_last_us.store(
        elapsed.as_micros().min(u64::MAX as u128) as u64,
        Ordering::Relaxed,
    );
    if elapsed >= SLOW_RECOMPUTE {
        tracing::warn!(
            elapsed_ms = elapsed.as_millis() as u64,
            conns = conn_count,
            nodes = node_count,
            "mesh map recomputation slow"
        );
    }
}

fn pair(a: PublicKey, b: PublicKey) -> (PublicKey, PublicKey) {
    if a <= b {
        (a, b)
    } else {
        (b, a)
    }
}

/// One metered mesh peer of a machine connection.
struct MeteredPeer {
    user: String,
    streams: Vec<MeterStream>,
}

/// What one machine connection's usage reports hold open in the meter.
/// Dropped with the connection: every stream it reported closes.
struct MachineUsage {
    mesh: Arc<MeshState>,
    machine: String,
    peers: HashMap<PublicKey, MeteredPeer>,
    /// Warned about an ignored entry (once per connection).
    warned: bool,
}

impl MachineUsage {
    fn streams(&self) -> u64 {
        self.peers.values().map(|p| p.streams.len() as u64).sum()
    }

    /// Applies a full snapshot from the machine.
    fn apply(
        &mut self,
        relay: &Relay,
        allowed: &RwLock<HashSet<PublicKey>>,
        node_key: &PublicKey,
        peers: Vec<proto::PeerUsage>,
    ) {
        let mesh = &relay.mesh;
        let before = self.streams();
        let mut seen = HashSet::new();
        let mut rejected = 0u64;
        for entry in peers.into_iter().take(proto::MAX_USAGE_PEERS) {
            if !seen.insert(entry.peer) {
                continue;
            }
            // Only a peer the relay put in this machine's map (owner, share
            // list, approved team device), and only as that peer's own
            // account: a machine cannot charge anyone else.
            let is_peer = allowed.read().expect("allowed").contains(&entry.peer);
            let node = || {
                mesh.nodes
                    .lock()
                    .expect("nodes")
                    .get(&entry.peer)
                    .and_then(Node::identity)
                    .filter(|who| who.user == entry.user)
            };
            let Some(who) = is_peer.then(node).flatten() else {
                rejected += 1;
                seen.remove(&entry.peer);
                continue;
            };
            // Nothing is metered for an account while it is erased, nor after:
            // its node is gone by then, so it is looked up again. What the
            // peer had open closes.
            let hold = relay.erasures.try_hold_sync(&[&who.account, &who.user]);
            let still = hold.is_some()
                && node().is_some_and(|now| now.account == who.account && now.user == who.user);
            if !still {
                seen.remove(&entry.peer);
                continue;
            }
            let open = entry.open.min(MAX_OPEN_PER_PEER) as usize;
            let p = self.peers.entry(entry.peer).or_insert_with(|| MeteredPeer {
                user: who.user.clone(),
                streams: Vec::new(),
            });
            while p.streams.len() < open {
                match relay.meter.enter_mesh_enforced(&who, &self.machine) {
                    Ok(Some(s)) => p.streams.push(s),
                    Ok(None) => break,
                    Err(refusal) => {
                        // A new session past an enforced plan's cap: leave
                        // the peer out of the machine's map so the machine
                        // drops it. Sessions already held are never here.
                        mesh.denied
                            .lock()
                            .expect("denied")
                            .insert((*node_key, entry.peer), Instant::now() + DENY_FOR);
                        mesh.sessions_refused.fetch_add(1, Ordering::Relaxed);
                        mesh.changed();
                        tracing::info!(
                            machine = %self.machine, peer = %entry.peer.short(),
                            code = refusal.code, "mesh session refused by the plan limit"
                        );
                        break;
                    }
                }
            }
            p.streams.truncate(open);
            if entry.live && !p.streams.is_empty() {
                relay.meter.mark_live(&who.user, &self.machine);
            }
        }
        // Peers the snapshot no longer names close.
        self.peers
            .retain(|k, p| seen.contains(k) && !p.streams.is_empty());
        let after = self.streams();
        mesh.metered_streams.fetch_add(after, Ordering::Relaxed);
        mesh.metered_streams.fetch_sub(before, Ordering::Relaxed);
        if rejected > 0 {
            mesh.usage_rejected.fetch_add(rejected, Ordering::Relaxed);
            if !std::mem::replace(&mut self.warned, true) {
                tracing::warn!(
                    machine = %self.machine, rejected,
                    "mesh usage report names peers outside this machine's map; ignored"
                );
            }
        }
    }

    /// Relayed packets between this machine and a metered peer: those
    /// sessions cross the relay (relay hours).
    fn attribute(&self, relay: &Relay, machine_key: &PublicKey) {
        if self.peers.is_empty() {
            return;
        }
        let seen = relay.mesh.pair_seen.lock().expect("pair seen");
        for (peer, p) in &self.peers {
            if let Some(at) = seen.get(&pair(*machine_key, *peer)) {
                relay.meter.relayed(&p.user, &self.machine, *at);
            }
        }
    }
}

impl Drop for MachineUsage {
    fn drop(&mut self) {
        // The streams close with their guards; the gauge follows.
        self.mesh
            .metered_streams
            .fetch_sub(self.streams(), Ordering::Relaxed);
    }
}

fn text(msg: &ServerMsg) -> Message {
    Message::Text(serde_json::to_string(msg).expect("json").into())
}

fn send(tx: &mpsc::Sender<Message>, msg: &ServerMsg) {
    let _ = tx.try_send(text(msg));
}

fn refuse(status: StatusCode, message: &str) -> Response {
    (status, message.to_owned()).into_response()
}

/// `GET /v1/mesh/connect`.
pub(crate) async fn connect(
    State(relay): State<Relay>,
    headers: HeaderMap,
    extensions: Extensions,
    upgrade: WebSocketUpgrade,
) -> Response {
    if !relay.config.mesh.enabled {
        return refuse(StatusCode::NOT_FOUND, "this relay has no mesh coordinator");
    }
    if relay.is_draining() {
        return crate::server::draining_response();
    }
    let joining = match authenticate(&relay, &headers).await {
        Ok(j) => j,
        Err(r) => return r,
    };
    if let Owner::Account { account, .. } = &joining.owner {
        if let Err(wait) = relay.mesh.admit_account(account, Instant::now()) {
            let mut response = refuse(
                StatusCode::TOO_MANY_REQUESTS,
                "this account's mesh clients connect too often",
            );
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, wait.into());
            return response;
        }
    }
    // Refuses what is already known to fail, with an HTTP status. The join is
    // settled after the hello.
    if let Err(refusal) = with_join_locks(&relay, &joining, |locks| {
        check_join(&relay, locks, &joining, None)
    }) {
        return refuse(refusal.status, refusal.reason);
    }
    let ip = extensions.get::<ConnectInfo<SocketAddr>>().map(|peer| {
        let forwarded = headers.get_all("x-forwarded-for").iter();
        relay
            .config
            .trusted_proxies
            .client_ip(peer.0.ip(), forwarded.filter_map(|v| v.to_str().ok()))
    });
    // The client's own name and version (cua-mesh/x.y.z; older clients send
    // none), for the logs of a loop.
    let agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map_or_else(|| "none".to_owned(), |ua| ua.chars().take(80).collect());
    upgrade
        .max_message_size(proto::MAX_RELAY_PACKET + 64)
        // Mesh frames are a WireGuard packet or a small control message; the
        // WebSocket default (128 KiB, allocated per connection up front)
        // made each idle node cost the relay ~150 KiB.
        .read_buffer_size(MESH_READ_BUFFER)
        .on_upgrade(move |socket| async move { session(relay, joining, ip, agent, socket).await })
}

#[allow(clippy::result_large_err)]
async fn authenticate(relay: &Relay, headers: &HeaderMap) -> Result<Joining, Response> {
    if let Some(id) = headers
        .get(proto::MACHINE_ID_HEADER)
        .and_then(|v| v.to_str().ok())
    {
        if !valid_machine_id(id) {
            return Err(refuse(StatusCode::BAD_REQUEST, "invalid machine id"));
        }
        if let Some(index) = relay.token_index(headers) {
            return Ok(Joining {
                owner: Owner::Machine {
                    id: id.to_owned(),
                    registrant: relay.registrant_name(&Registrant::Static(index)),
                },
                token_sha256: None,
                ticket: None,
            });
        }
        let record = bearer(headers, header::AUTHORIZATION.as_str())
            .filter(|t| t.starts_with(MACHINE_TOKEN_PREFIX))
            .and_then(|t| relay.machine_for_token(t));
        return match record {
            Some(r) if r.id == id => Ok(Joining {
                owner: Owner::Machine {
                    id: r.id,
                    registrant: crate::server::account_registrant(&r.owner.id),
                },
                token_sha256: Some(r.token_sha256),
                ticket: None,
            }),
            Some(_) => Err(refuse(
                StatusCode::FORBIDDEN,
                "machine token belongs to another machine id",
            )),
            None => Err(refuse(StatusCode::UNAUTHORIZED, "invalid machine token")),
        };
    }
    // A client device.
    match (account_token(headers), &relay.config.oidc) {
        (Some(token), Some(oidc)) => {
            let who = relay
                .account_for_token(oidc, token)
                .await
                .map_err(|e| refuse(StatusCode::UNAUTHORIZED, &e.client_message()))?;
            let ticket = JoinTicket::new(&relay.mesh, &who);
            let gate =
                crate::device_api::gate(relay, crate::device_api::session_header(headers), &who)
                    .map_err(|m| refuse(StatusCode::FORBIDDEN, &m))?;
            Ok(Joining {
                owner: Owner::Account {
                    user: who.user,
                    account: who.account,
                    email: who.email,
                    name: who.name,
                    device: gate.device().map(str::to_owned),
                },
                token_sha256: None,
                ticket: Some(ticket),
            })
        }
        // Static-token relays: anyone may connect, and peers with nothing
        // until a machine accepts its pairing proof.
        _ if !relay.config.tokens.is_empty() => Ok(Joining {
            owner: Owner::Static,
            token_sha256: None,
            ticket: None,
        }),
        _ => Err(refuse(
            StatusCode::UNAUTHORIZED,
            "sign in: this relay accepts account tokens",
        )),
    }
}

/// The tables a join is decided on, all locked.
struct JoinLocks<'a> {
    /// The HTTPS tunnels (for a static token only: nothing else needs them,
    /// and every request looks its machine up there).
    machines: Option<&'a HashMap<String, Arc<Machine>>>,
    nodes: &'a mut HashMap<PublicKey, Node>,
    pairs: &'a mut BTreeSet<(String, PublicKey)>,
    conns: &'a mut HashMap<PublicKey, Conn>,
}

/// Runs `decide` with the tables `joining` is decided on locked, in the
/// module's lock order.
fn with_join_locks<T>(
    relay: &Relay,
    joining: &Joining,
    decide: impl FnOnce(&mut JoinLocks<'_>) -> T,
) -> T {
    let mesh = &relay.mesh;
    let by_static_token =
        matches!(&joining.owner, Owner::Machine { registrant, .. } if !is_account(registrant));
    let machines = by_static_token.then(|| relay.machines.lock().expect("machines"));
    let mut nodes = mesh.nodes.lock().expect("nodes");
    let mut pairs = mesh.pairs.lock().expect("pairs");
    let mut conns = mesh.conns.lock().expect("conns");
    decide(&mut JoinLocks {
        machines: machines.as_deref(),
        nodes: &mut nodes,
        pairs: &mut pairs,
        conns: &mut conns,
    })
}

/// Whether a static token other than `registrant` claims machine `id`: one
/// this relay still accepts. A claim outlives the connection, because the
/// clients paired with `id` would follow whoever joins as it.
fn claimed_by_other(
    relay: &Relay,
    nodes: &HashMap<PublicKey, Node>,
    id: &str,
    registrant: &str,
) -> bool {
    nodes.values().any(|n| {
        matches!(&n.owner, Owner::Machine { id: m, registrant: r }
            if m == id && r != registrant && relay.is_static_registrant(r))
    })
}

/// The ids of the machines connected as `registrant`.
fn connected_ids<'a>(
    conns: &'a HashMap<PublicKey, Conn>,
    registrant: &'a str,
) -> impl Iterator<Item = &'a str> {
    conns.values().filter_map(move |c| match &c.owner {
        Owner::Machine { id, registrant: r } if r == registrant => Some(id.as_str()),
        _ => None,
    })
}

/// Whether `joining` may join now, as node `key` once it is known. The answer
/// holds only while the locks are kept.
fn check_join(
    relay: &Relay,
    locks: &JoinLocks<'_>,
    joining: &Joining,
    key: Option<&PublicKey>,
) -> Result<(), Refusal> {
    // Under the `conns` lock: the drain closes what is in there after it
    // starts, and would not see a connection that joins later.
    if relay.is_draining() {
        return Err(Refusal::DRAINING);
    }
    match &joining.owner {
        Owner::Machine { id, registrant } if is_account(registrant) => {
            let account = registrant.strip_prefix("account:");
            if account.is_some_and(|a| relay.erasures.is_erasing(a)) {
                return Err(Refusal::ERASED);
            }
            let record = relay.directory.get(id).filter(|r| {
                account == Some(r.owner.id.as_str())
                    && joining.token_sha256.as_ref() == Some(&r.token_sha256)
            });
            match record {
                None => Err(Refusal::MACHINE_REVOKED),
                Some(r) if relay.directory.is_detached(&r) => Err(Refusal::DETACHED),
                Some(_) => Ok(()),
            }
        }
        Owner::Machine { id, registrant } => {
            if relay.directory.get(id).is_some() {
                return Err(Refusal::ACCOUNT_MACHINE);
            }
            let tunnels = || locks.machines.into_iter().flatten();
            if tunnels().any(|(m, tunnel)| {
                m == id && relay.registrant_name(&tunnel.registrant) != *registrant
            }) || claimed_by_other(relay, locks.nodes, id, registrant)
            {
                return Err(Refusal::OTHER_TOKEN);
            }
            // As for a tunnel: every computer the token has connected, by
            // tunnel or mesh, counts once.
            let mut ids: HashSet<&str> = connected_ids(locks.conns, registrant).collect();
            ids.extend(
                tunnels()
                    .filter(|(_, tunnel)| relay.registrant_name(&tunnel.registrant) == *registrant)
                    .map(|(m, _)| m.as_str()),
            );
            ids.remove(id.as_str());
            if ids.len() >= relay.config.max_machines_per_token {
                return Err(Refusal::TOKEN_LIMIT);
            }
            Ok(())
        }
        Owner::Account {
            account,
            user,
            device,
            ..
        } => {
            // In this order: an erasure leaves its mark in `grants` before it
            // lets go of the account.
            let erased = joining.ticket.as_ref().is_none_or(|ticket| {
                !ticket.is_valid()
                    || relay.erasures.is_erasing(account)
                    || relay.erasures.is_erasing(user)
                    || relay.erased_since(account, user, ticket.issued_at)
            });
            if erased {
                return Err(Refusal::ERASED);
            }
            if !crate::device_api::still_admitted(relay, account, device.as_deref()) {
                return Err(Refusal::DEVICE);
            }
            Ok(())
        }
        Owner::Static => {
            let paired: HashSet<&PublicKey> = locks.pairs.iter().map(|(_, c)| c).collect();
            if key.is_some_and(|k| paired.contains(k)) {
                return Ok(());
            }
            // Connected static-relay clients no machine has accepted yet.
            let unpaired = locks
                .conns
                .iter()
                .filter(|(k, c)| c.owner == Owner::Static && Some(*k) != key && !paired.contains(k))
                .count();
            if unpaired >= MAX_ANONYMOUS {
                return Err(Refusal::TOO_MANY_UNPAIRED);
            }
            Ok(())
        }
    }
}

/// The account client nodes to forget so that `owner`'s node `key` fits its
/// device's and its account's limits: those offline for longest.
fn room_for(
    locks: &JoinLocks<'_>,
    key: &PublicKey,
    owner: &Owner,
) -> Result<Vec<PublicKey>, Refusal> {
    let Owner::Account {
        account, device, ..
    } = owner
    else {
        return Ok(Vec::new());
    };
    let device_of = |n: &Node| match &n.owner {
        Owner::Account { device, .. } => device.clone(),
        _ => None,
    };
    let known = locks.nodes.get(key);
    let mut others: Vec<&Node> = locks
        .nodes
        .values()
        .filter(|n| {
            n.node_key != *key
                && matches!(&n.owner, Owner::Account { account: a, .. } if a == account)
        })
        .collect();
    // Longest offline first.
    others.sort_unstable_by_key(|n| (n.last_seen, n.generation));
    let surplus = |held: &[&Node], limit: usize, full: Refusal| {
        let excess = (held.len() + 1).saturating_sub(limit);
        let offline: Vec<PublicKey> = held
            .iter()
            .filter(|n| !n.joining && !locks.conns.contains_key(&n.node_key))
            .take(excess)
            .map(|n| n.node_key)
            .collect();
        if offline.len() < excess {
            return Err(full);
        }
        Ok(offline)
    };
    let mut forget = Vec::new();
    if device.is_some() && known.is_none_or(|n| device_of(n) != *device) {
        let same_device: Vec<&Node> = others
            .iter()
            .copied()
            .filter(|n| device_of(n) == *device)
            .collect();
        forget = surplus(&same_device, MAX_CLIENTS_PER_DEVICE, Refusal::DEVICE_LIMIT)?;
    }
    if known.is_none() {
        others.retain(|n| !forget.contains(&n.node_key));
        forget.extend(surplus(
            &others,
            MAX_CLIENTS_PER_ACCOUNT,
            Refusal::ACCOUNT_LIMIT,
        )?);
    }
    Ok(forget)
}

/// What [`register_node`] did.
struct Registered {
    generation: u64,
    /// The registry on disk changes by more than `last_seen`.
    fresh: bool,
    /// The registry keeps this node.
    stored: bool,
}

/// Checks the join again and puts `node` in the registry. A refused node
/// leaves the ones already in, and their connections, untouched.
fn register_node(relay: &Relay, joining: &Joining, mut node: Node) -> Result<Registered, Refusal> {
    let mesh = &relay.mesh;
    let key = node.node_key;
    with_join_locks(relay, joining, |locks| {
        check_join(relay, locks, joining, Some(&key))?;
        let old = locks.nodes.get(&key);
        // A key belongs to one owner (a device or a machine) for life, or
        // until its machine is no longer its registrant's.
        let same_owner = old.is_none_or(|old| match (&old.owner, &node.owner) {
            (
                Owner::Machine { id, registrant },
                Owner::Machine {
                    id: new_id,
                    registrant: new_registrant,
                },
            ) => {
                (id == new_id && registrant == new_registrant)
                    || !holds_machine(relay, id, registrant)
            }
            (Owner::Account { account: a, .. }, Owner::Account { account: b, .. }) => a == b,
            (Owner::Static, Owner::Static) => true,
            _ => false,
        });
        if !same_owner {
            return Err(Refusal::OTHER_OWNER);
        }
        let is_paired = locks.pairs.iter().any(|(_, c)| *c == key);
        let was_stored = old.is_some_and(|o| is_stored(o.ephemeral, &o.owner, is_paired));
        let stored = is_stored(node.ephemeral, &node.owner, is_paired);
        // Only rewrite the registry when `encode()`'s output actually changes:
        // ephemeral clients and unpaired static clients are never written.
        let mut fresh = was_stored != stored
            || (stored
                && old.is_some_and(|o| {
                    o.disco_key != node.disco_key
                        || o.quic_pin != node.quic_pin
                        || o.kind != node.kind
                        || o.owner != node.owner
                        || o.name != node.name
                        || o.version != node.version
                }));
        let forget = room_for(locks, &key, &node.owner)?;
        // The last check: a node refused above does not count as added, and
        // nothing has changed yet.
        if stored && !was_stored {
            if let Some(registrant) = node.owner.registrant() {
                let machines = if is_account(&registrant) {
                    relay.config.max_machines_per_account
                } else {
                    relay.config.max_machines_per_token
                };
                mesh.count_limited(mesh.new_nodes.lock().expect("new nodes").admit(
                    registrant.as_str(),
                    MAX_NEW_NODES_PER_WINDOW.max(machines),
                    Instant::now(),
                ))
                .map_err(|_| Refusal::TOO_MANY_NEW)?;
            }
        }
        // The machine this key was before is no longer its registrant's
        // (checked above): the clients paired with it are not this one's.
        let left = old.and_then(|old| match &old.owner {
            Owner::Machine { id, .. } if old.owner != node.owner => Some(id.clone()),
            _ => None,
        });
        if let Some(left) = left {
            let before = locks.pairs.len();
            locks.pairs.retain(|(m, _)| *m != left);
            fresh |= before != locks.pairs.len();
        }
        if let Owner::Machine { id, registrant } = &node.owner {
            // One node per machine: a new key replaces the registrant's old
            // one. Any other registrant left here has lost the id
            // ([`check_join`] refuses the join otherwise), and the clients
            // paired with its machine are not this one's.
            let replaced: Vec<PublicKey> = locks
                .nodes
                .iter()
                .filter(|(k, n)| **k != key && n.machine_id() == Some(id.as_str()))
                .map(|(k, _)| *k)
                .collect();
            for k in replaced {
                if let Some(n) = locks.nodes.remove(&k) {
                    fresh |= !n.ephemeral;
                    if !matches!(&n.owner, Owner::Machine { registrant: r, .. } if r == registrant)
                    {
                        locks.pairs.retain(|(m, _)| m != id);
                    }
                }
                if let Some(conn) = locks.conns.remove(&k) {
                    conn.end(
                        proto::CLOSE_REPLACED,
                        "replaced: this machine connected with a new node key",
                    );
                }
            }
        }
        // Until the session says where it can be reached now.
        if let Some(old) = locks.nodes.get(&key) {
            node.endpoints = old.endpoints.clone();
        }
        let generation = mesh.generation.fetch_add(1, Ordering::SeqCst) + 1;
        node.generation = generation;
        node.joining = true;
        // Whoever comes back with a forgotten key is registered again.
        for k in forget {
            fresh |= locks.nodes.remove(&k).is_some_and(|n| !n.ephemeral);
        }
        locks.nodes.insert(key, node);
        Ok(Registered {
            generation,
            fresh,
            stored,
        })
    })
}

/// Whether `registrant` still has machine `id`: its account owns the record,
/// or its static token is accepted and no account took the id.
fn holds_machine(relay: &Relay, id: &str, registrant: &str) -> bool {
    match relay.directory.get(id) {
        Some(r) => registrant.strip_prefix("account:") == Some(r.owner.id.as_str()),
        None => relay.is_static_registrant(registrant),
    }
}

/// Checks the join a last time and makes `conn` the live connection of node
/// `key`, which [`register_node`] registered with the same generation.
/// Returns the connection it replaces.
fn go_live(
    relay: &Relay,
    joining: &Joining,
    key: PublicKey,
    conn: Conn,
) -> Result<Option<Conn>, Refusal> {
    with_join_locks(relay, joining, |locks| {
        check_join(relay, locks, joining, Some(&key))?;
        match locks.nodes.get_mut(&key) {
            Some(node) if node.generation == conn.generation => node.joining = false,
            _ => return Err(Refusal::REPLACED),
        }
        if let Owner::Account {
            account, device, ..
        } = &joining.owner
        {
            // Under the locks: an erasure ends this connection before it
            // drops the account's audit log.
            relay.devices.audit_throttled(
                &format!("mesh:{}", key.short()),
                account,
                AuditEvent::new("mesh_connected")
                    .device(device.as_deref())
                    .detail(format!("node {}", key.short())),
            );
        }
        Ok(locks.conns.insert(key, conn))
    })
}

async fn session(
    relay: Relay,
    joining: Joining,
    ip: Option<IpAddr>,
    agent: String,
    socket: WebSocket,
) {
    let owner = joining.owner.clone();
    let (mut sink, mut stream) = socket.split();
    let server = SecretKey::generate();
    let nonce = hex::encode(rand::random::<[u8; 16]>());
    let challenge = ServerMsg::Challenge {
        version: proto::VERSION,
        server_key: server.public(),
        nonce: nonce.clone(),
    };
    if sink
        .send(Message::Text(
            serde_json::to_string(&challenge).expect("json").into(),
        ))
        .await
        .is_err()
    {
        return;
    }
    let hello = match tokio::time::timeout(Duration::from_secs(10), stream.next()).await {
        Ok(Some(Ok(Message::Text(t)))) => serde_json::from_str::<ClientMsg>(t.as_str()).ok(),
        _ => None,
    };
    let Some(ClientMsg::Hello {
        version,
        kind,
        node_key,
        disco_key,
        quic_pin,
        name,
        endpoints,
        proof,
        ephemeral,
    }) = hello
    else {
        return;
    };
    let error = |message: &str| {
        Message::Text(
            serde_json::to_string(&ServerMsg::Error {
                message: message.to_owned(),
            })
            .expect("json")
            .into(),
        )
    };
    if version != proto::VERSION {
        let _ = sink
            .send(error(&format!(
                "this relay speaks mesh v{}; the node speaks v{version}",
                proto::VERSION
            )))
            .await;
        return;
    }
    if !proto::verify_hello_proof(&server, &node_key, &nonce, &proof) {
        let _ = sink.send(error("the node key proof does not verify")).await;
        return;
    }
    let expected_kind = match owner {
        Owner::Machine { .. } => NodeKind::Machine,
        _ => NodeKind::Client,
    };
    if kind != expected_kind {
        let _ = sink
            .send(error("node kind does not match its credentials"))
            .await;
        return;
    }
    if !is_quic_pin(&quic_pin) {
        let _ = sink
            .send(error("the QUIC certificate pin is malformed"))
            .await;
        return;
    }
    let mesh = &relay.mesh;
    // The key is proven, so this counts one node, not whoever claims it.
    if let Err(wait) = mesh.admit(&node_key, Instant::now()) {
        match mesh.limited_log(&node_key, Instant::now()) {
            LimitedLog::First => {
                tracing::warn!(node = %node_key.short(), ?kind, %agent, retry_after_s = wait, "mesh node connects too often");
            }
            LimitedLog::Summary(refused) => {
                tracing::warn!(
                    node = %node_key.short(), ?kind, %agent, refused,
                    interval_s = LIMITED_LOG_INTERVAL.as_secs(),
                    "mesh node still connects too often"
                );
            }
            LimitedLog::Quiet => {}
        }
        // Clients before the 0.16 backoff ignore the retry-after and come
        // straight back: holding the socket open for a few seconds first
        // slows them to a fraction of the pace, and costs the relay a
        // parked task.
        tokio::time::sleep(Duration::from_secs(wait.min(LIMITED_HOLD_S))).await;
        let _ = sink
            .send(close(
                proto::CLOSE_RATE_LIMITED,
                &proto::retry_after_reason(wait),
            ))
            .await;
        return;
    }
    let registered = register_node(
        &relay,
        &joining,
        Node {
            node_key,
            disco_key,
            quic_pin,
            kind,
            owner: owner.clone(),
            name: short_name(&name),
            // Those of a hello are a change like any other, below.
            endpoints: Vec::new(),
            version,
            last_seen: crate::assertion::now_secs(),
            ephemeral,
            generation: 0,
            token_sha256: joining.token_sha256.clone(),
            joining: true,
        },
    );
    let Registered {
        generation,
        fresh,
        stored,
    } = match registered {
        Ok(r) => r,
        Err(refusal) => {
            tracing::info!(node = %node_key.short(), ?kind, reason = refusal.reason, "mesh node refused");
            let _ = sink.send(close(refusal.code, refusal.reason)).await;
            return;
        }
    };
    // A new key or owner is saved before the node is welcomed, so a crash
    // right after cannot forget it (endpoint updates are batched instead).
    // A failed save is reported by the saver; the node is welcomed anyway:
    // it registers again whenever it reconnects.
    if fresh {
        if !mesh.persist().await {
            tracing::warn!(node = %node_key, "mesh node welcomed before it could be saved");
        }
    } else if stored {
        mesh.touched();
    }
    let mode = match &owner {
        Owner::Machine { registrant, .. } if !is_account(registrant) => Mode::Static,
        Owner::Static => Mode::Static,
        _ => Mode::Account,
    };
    // Account machines report their peers' streams for the meter (a
    // relay that meters nothing asks for none).
    let account_machine =
        matches!(&owner, Owner::Machine { registrant, .. } if is_account(registrant));
    let meters = account_machine && relay.config.oidc.is_some() && relay.meter.config().enabled;
    let welcome = ServerMsg::Welcome {
        version: proto::VERSION,
        addr: node_key.mesh_addr(),
        mode,
        stun: relay.config.mesh.stun.clone(),
        usage: if meters { proto::USAGE_VERSION } else { 0 },
    };
    if sink
        .send(Message::Text(
            serde_json::to_string(&welcome).expect("json").into(),
        ))
        .await
        .is_err()
    {
        if mesh.release_node(&node_key, &owner, ephemeral, generation) {
            mesh.touched();
        }
        return;
    }
    let (tx, mut rx) = mpsc::channel::<Message>(QUEUE);
    let allowed: Arc<RwLock<HashSet<PublicKey>>> = Arc::default();
    let conn = Conn {
        token_sha256: joining.token_sha256.clone(),
        queued: Queued::new(&mesh.queued),
        ..Conn::new(tx.clone(), owner.clone(), generation, allowed.clone())
    };
    let ended = conn.ended.clone();
    let old = match go_live(&relay, &joining, node_key, conn) {
        Ok(old) => old,
        Err(refusal) => {
            tracing::info!(node = %node_key.short(), ?kind, reason = refusal.reason, "mesh node refused");
            if mesh.release_node(&node_key, &owner, ephemeral, generation) {
                mesh.touched();
            }
            let _ = sink.send(close(refusal.code, refusal.reason)).await;
            return;
        }
    };
    // From here on an erasure finds the connection itself.
    drop(joining);
    if let Some(old) = old {
        // The same node reconnected: the newer connection wins. A live old
        // connection means a second process holds this node key; it is told
        // so, and a node that keeps hearing it stops reconnecting.
        tracing::info!(node = %node_key.short(), %agent, "mesh node replaced its older connection");
        old.end(
            proto::CLOSE_REPLACED,
            "replaced: another connection with the same node key took over",
        );
    }
    tracing::info!(node = %node_key.short(), ?kind, "mesh node connected");
    let mut later = change_endpoints(&relay, &node_key, endpoints, Instant::now());
    mesh.changed();
    let mut writer = tokio::spawn(async move {
        while let Some(m) = rx.recv().await {
            let close = matches!(m, Message::Close(_));
            if sink.send(m).await.is_err() || close {
                return;
            }
        }
    });

    let mut usage = meters.then(|| MachineUsage {
        mesh: mesh.clone(),
        machine: match &owner {
            Owner::Machine { id, .. } => id.clone(),
            _ => String::new(),
        },
        peers: HashMap::new(),
        warned: false,
    });
    let source = PairSource::new(&owner, ip, node_key);
    let mut sender = Sender::new(node_key, disco_key, tx.clone());
    sender.account = owner
        .registrant()
        .filter(|account| is_account(account))
        .map(|account| mesh.hashes.account(&account));
    let mut pairing = Bucket::full(PAIRING_BURST, relay.budget.clock().now());
    // A node that joins while nothing is forwarded hears it at once.
    if let Err(refusal) = relay.budget.check() {
        sender.notice(&refusal, relay.budget.clock().now());
    }
    let mut attribute = tokio::time::interval(ATTRIBUTE_EVERY);
    attribute.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut heard = tokio::time::Instant::now();
    loop {
        let metering = usage.as_ref().is_some_and(|u| !u.peers.is_empty());
        let msg = tokio::select! {
            biased;
            () = ended.cancelled() => break,
            _ = attribute.tick(), if metering => {
                if let Some(u) = &usage {
                    u.attribute(&relay, &node_key);
                }
                continue;
            }
            () = tokio::time::sleep_until(later.as_ref().map_or(heard, |l| l.at.into())), if later.is_some() => {
                if let Some(l) = later.take() {
                    later = change_endpoints(&relay, &node_key, l.endpoints, Instant::now());
                }
                continue;
            }
            m = tokio::time::timeout_at(heard + IDLE, stream.next()) => match m {
                Ok(Some(Ok(m))) => m,
                _ => break,
            },
        };
        heard = tokio::time::Instant::now();
        match msg {
            Message::Binary(b) => relay_packet(&relay, &mut sender, &allowed, &b),
            Message::Text(t) => {
                let Ok(msg) = serde_json::from_str::<ClientMsg>(t.as_str()) else {
                    continue;
                };
                if let ClientMsg::Usage { v, peers } = msg {
                    // Unknown versions are ignored (a newer machine).
                    if v == proto::USAGE_VERSION {
                        mesh.usage_reports.fetch_add(1, Ordering::Relaxed);
                        match &mut usage {
                            Some(u) => {
                                u.apply(&relay, &allowed, &node_key, peers);
                                u.attribute(&relay, &node_key);
                            }
                            None => {
                                mesh.usage_rejected
                                    .fetch_add(peers.len() as u64, Ordering::Relaxed);
                            }
                        }
                    }
                    continue;
                }
                if let ClientMsg::Endpoints { endpoints } = msg {
                    // In place of any that still wait.
                    later = change_endpoints(&relay, &node_key, endpoints, Instant::now());
                    continue;
                }
                control(&relay, &node_key, &owner, &source, &mut pairing, &tx, msg);
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    drop(usage);
    // What a departure changes on disk is `last_seen` at most: forgotten
    // nodes (ephemeral, unpaired static) are never written.
    if mesh.release_node(&node_key, &owner, ephemeral, generation) {
        mesh.touched();
    }
    mesh.changed();
    if ended.is_cancelled() {
        // The close frame says why. What the node still sends is discarded,
        // so the frame is not lost to a reset.
        drop(tx);
        let _ = tokio::time::timeout(CLOSE_FLUSH, async {
            let _ = (&mut writer).await;
            while let Some(Ok(_)) = stream.next().await {}
        })
        .await;
    }
    writer.abort();
    tracing::info!(node = %node_key.short(), "mesh node disconnected");
}

/// A token bucket on a caller-supplied clock.
struct Bucket {
    tokens: f64,
    at: Instant,
}

impl Bucket {
    fn full(burst: f64, now: Instant) -> Self {
        Self {
            tokens: burst,
            at: now,
        }
    }

    fn take(&mut self, per_sec: f64, burst: f64, now: Instant) -> bool {
        let gained = now.saturating_duration_since(self.at).as_secs_f64() * per_sec;
        self.tokens = (self.tokens + gained).min(burst);
        self.at = now;
        let ok = self.tokens >= 1.0;
        if ok {
            self.tokens -= 1.0;
        }
        ok
    }
}

/// What a session remembers about the packets its node sends.
struct Sender {
    key: PublicKey,
    /// The disco key the node registered: its discovery packets name it.
    disco_key: PublicKey,
    tx: mpsc::Sender<Message>,
    /// When traffic to each peer was last noted for relay hours.
    marks: HashMap<PublicKey, Instant>,
    /// Discovery allowance per peer.
    discovery: HashMap<PublicKey, Bucket>,
    /// When the node was last told that the relay forwards nothing.
    noticed: Option<Instant>,
    /// The account whose share of the reserve its discovery packets use
    /// (`None`: a static relay's node, which shares it with no other account).
    account: Option<u64>,
}

impl Sender {
    fn new(key: PublicKey, disco_key: PublicKey, tx: mpsc::Sender<Message>) -> Self {
        Self {
            key,
            disco_key,
            tx,
            marks: HashMap::new(),
            discovery: HashMap::new(),
            noticed: None,
            account: None,
        }
    }

    /// Whether `packet` is path discovery. The relay cannot read it (it is
    /// sealed between the peers), so it goes by its exact shape, the sender's
    /// own disco key and a rate no real node passes; anything else is traffic.
    fn class_of(&mut self, dst: &PublicKey, packet: &[u8], now: Instant) -> Class {
        if !cua_mesh::disco::is_well_formed(packet)
            || cua_mesh::disco::sender(packet) != Some(self.disco_key)
        {
            return Class::Data;
        }
        if self.discovery.len() > 4096 {
            self.discovery.clear();
        }
        let bucket = self
            .discovery
            .entry(*dst)
            .or_insert_with(|| Bucket::full(DISCOVERY_BURST, now));
        if bucket.take(DISCOVERY_PER_SEC, DISCOVERY_BURST, now) {
            Class::Discovery
        } else {
            Class::Data
        }
    }

    /// Tells the node why its packets go nowhere, now and then. A notice its
    /// queue had no room for is sent with the next refusal.
    fn notice(&mut self, refusal: &egress::Refusal, now: Instant) {
        let due = self
            .noticed
            .is_none_or(|at| now.saturating_duration_since(at) >= UNAVAILABLE_NOTICE_EVERY);
        if due && self.tx.try_send(text(&unavailable(refusal))).is_ok() {
            self.noticed = Some(now);
        }
    }
}

/// What nodes are told about `refusal`: no totals, which are the operator's.
fn unavailable(refusal: &egress::Refusal) -> ServerMsg {
    ServerMsg::RelayUnavailable {
        code: refusal.code().into(),
        message: refusal.message(),
        resets_at: match refusal {
            egress::Refusal::LimitReached { resets_at, .. } => Some(*resets_at),
            egress::Refusal::Unsaved | egress::Refusal::Claiming => None,
        },
    }
}

/// The budget for a discovery packet of `account`: out of the reserve once
/// there is no other, and then no more than its share, which leaves the rest
/// to everyone else.
fn pay_for_discovery(
    relay: &Relay,
    account: Option<u64>,
    bytes: usize,
) -> Result<egress::Reservation, egress::Refusal> {
    let refusal = match relay.budget.try_reserve(Class::Data, bytes) {
        Err(refusal @ egress::Refusal::LimitReached { .. }) => refusal,
        other => return other,
    };
    let (Some(account), egress::Refusal::LimitReached { period, .. }) = (account, refusal) else {
        return relay.budget.reserve(Class::Discovery, bytes);
    };
    let reserve = fair::Reserve {
        period,
        bytes: relay.budget.reserve_bytes(),
        shared: true,
    };
    let now = relay.budget.clock().now();
    let ledger = || relay.mesh.fair.lock().expect("fair");
    if !ledger().may_discover(account, reserve, now) {
        return Err(refusal);
    }
    let paid = relay.budget.reserve(Class::Discovery, bytes)?;
    ledger().discovered(account, egress::wire_bytes(bytes), reserve, now);
    Ok(paid)
}

fn relay_packet(
    relay: &Relay,
    sender: &mut Sender,
    allowed: &RwLock<HashSet<PublicKey>>,
    b: &[u8],
) {
    let mesh = &relay.mesh;
    let Some((proto::FRAME_SEND, dst, packet)) = proto::parse_frame(b) else {
        return;
    };
    if !relay.config.mesh.relay
        || packet.len() > proto::MAX_RELAY_PACKET
        || !allowed.read().expect("allowed").contains(&dst)
    {
        mesh.dropped.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let is_disco = cua_mesh::disco::is_disco(packet);
    let now = relay.budget.clock().now();
    let class = sender.class_of(&dst, packet, now);
    let refuse = |sender: &mut Sender, refusal: egress::Refusal| {
        mesh.dropped.fetch_add(1, Ordering::Relaxed);
        // Room is on its way: a lost packet is sent again.
        if refusal != egress::Refusal::Claiming {
            sender.notice(&refusal, now);
        }
    };
    // Before the connection table, which everything else needs too.
    if class == Class::Data {
        if let Err(refusal) = relay.budget.check() {
            return refuse(sender, refusal);
        }
    }
    let target = mesh
        .conns
        .lock()
        .expect("conns")
        .get(&dst)
        .map(|c| (c.tx.clone(), c.queued.clone()));
    let Some((t, queued)) = target else {
        mesh.dropped.fetch_add(1, Ordering::Relaxed);
        return;
    };
    // Room at the destination first: a packet it cannot take costs nothing.
    let bytes = FRAME_HEAD + packet.len();
    let Ok(slot) = t.try_reserve() else {
        mesh.dropped.fetch_add(1, Ordering::Relaxed);
        return;
    };
    let Some(waiting) = queued.packet(bytes) else {
        mesh.dropped.fetch_add(1, Ordering::Relaxed);
        return;
    };
    let paid = match class {
        Class::Discovery => pay_for_discovery(relay, sender.account, bytes),
        class => relay.budget.reserve(class, bytes),
    };
    if let Err(refusal) = paid {
        return refuse(sender, refusal);
    }
    let frame = proto::frame(proto::FRAME_RECV, &sender.key, packet);
    slot.send(Message::Binary(waiting.with(frame)));
    mesh.relayed_bytes
        .fetch_add(packet.len() as u64, Ordering::Relaxed);
    // WireGuard traffic of the pair crossed the relay (disco pings only look
    // for a direct path): noted at most once a second per destination, for
    // relay hours.
    if !is_disco {
        let now = Instant::now();
        let due = sender
            .marks
            .get(&dst)
            .is_none_or(|t| now.saturating_duration_since(*t) >= PAIR_MARK_EVERY);
        if due {
            if sender.marks.len() > 4096 {
                sender.marks.clear();
            }
            sender.marks.insert(dst, now);
            mesh.pair_seen
                .lock()
                .expect("pair seen")
                .insert(pair(sender.key, dst), now);
        }
    }
}

/// Endpoints a node changed to too soon after others, and when they are due.
struct LaterEndpoints {
    endpoints: Vec<SocketAddr>,
    at: Instant,
}

/// Node `me` can now be reached at `endpoints`: its peers are told, unless it
/// changed them too often lately. Then they are returned, to try again later.
#[must_use]
fn change_endpoints(
    relay: &Relay,
    me: &PublicKey,
    mut endpoints: Vec<SocketAddr>,
    now: Instant,
) -> Option<LaterEndpoints> {
    let mesh = &relay.mesh;
    endpoints.truncate(MAX_ENDPOINTS);
    let (changed, stored) = {
        let mut nodes = mesh.nodes.lock().expect("nodes");
        let n = nodes.get_mut(me)?;
        let changed = n.endpoints != endpoints;
        if changed {
            let admitted = mesh
                .endpoint_changes
                .lock()
                .expect("endpoint changes")
                .admit(me, MAX_ENDPOINT_CHANGES_PER_WINDOW, now);
            if let Err(wait) = admitted {
                let at = now + Duration::from_secs(wait);
                return Some(LaterEndpoints { endpoints, at });
            }
            n.endpoints = endpoints;
        }
        n.last_seen = crate::assertion::now_secs();
        let paired = !n.ephemeral
            && n.owner == Owner::Static
            && mesh
                .pairs
                .lock()
                .expect("pairs")
                .iter()
                .any(|(_, c)| c == me);
        (changed, is_stored(n.ephemeral, &n.owner, paired))
    };
    // Endpoints are never written: only `last_seen` changes on disk, and only
    // for nodes `encode()` persists.
    if stored {
        mesh.touched();
    }
    if changed {
        mesh.changed();
    }
    None
}

fn control(
    relay: &Relay,
    me: &PublicKey,
    owner: &Owner,
    source: &PairSource,
    pairing: &mut Bucket,
    tx: &mpsc::Sender<Message>,
    msg: ClientMsg,
) {
    let mesh = &relay.mesh;
    match msg {
        ClientMsg::Ping => send(tx, &ServerMsg::Pong),
        ClientMsg::Pair {
            machine_id,
            ts,
            proof,
        } => {
            if !matches!(owner, Owner::Static | Owner::Account { .. }) {
                return;
            }
            // Longer than any id: every answer repeats it.
            if machine_id.len() > PAIR_ID_MAX {
                return;
            }
            let fail = |reason: &str| {
                send(
                    tx,
                    &ServerMsg::PairResult {
                        machine_id: machine_id.clone(),
                        ok: false,
                        reason: reason.to_owned(),
                    },
                )
            };
            let at = relay.budget.clock().now();
            if !pairing.take(PAIRING_PER_SEC, PAIRING_BURST, at) {
                return fail("too many pairing requests from this client; try again later");
            }
            // It is passed on as it is, so it is nothing but a proof.
            if proof.len() != PAIR_PROOF_LEN || !proof.bytes().all(|b| b.is_ascii_hexdigit()) {
                return fail("the pairing proof is malformed");
            }
            let machine = mesh
                .nodes
                .lock()
                .expect("nodes")
                .values()
                .find(|n| n.machine_id() == Some(machine_id.as_str()))
                .cloned();
            let Some(machine) = machine else {
                return fail("that machine is not on the mesh");
            };
            if matches!(&machine.owner, Owner::Machine { registrant, .. } if is_account(registrant))
            {
                return fail("an account machine is shared from its owner's account, not paired");
            }
            let conn = mesh
                .conns
                .lock()
                .expect("conns")
                .get(&machine.node_key)
                .map(|c| c.tx.clone());
            let Some(conn) = conn else {
                return fail("that machine is offline");
            };
            let now = Instant::now();
            let held = mesh.hold_pair(
                PendingPair {
                    client: *me,
                    source: source.clone(),
                    machine_id: machine_id.clone(),
                    machine_key: machine.node_key,
                    expires: now + PAIR_ANSWER_WITHIN,
                },
                now,
            );
            let id = match held {
                Ok(id) => id,
                Err(reason) => return fail(reason),
            };
            let name = mesh
                .nodes
                .lock()
                .expect("nodes")
                .get(me)
                .map(|n| n.name.clone())
                .unwrap_or_default();
            let request = text(&ServerMsg::PairRequest {
                request_id: id.clone(),
                client_key: *me,
                ts,
                proof,
                name,
            });
            // Pairing leads to direct paths as discovery does, and is charged
            // like it, the longest answer included.
            let size = request.to_text().map_or(0, str::len) + PAIR_ANSWER_MAX;
            // A request that is not passed on waits for no answer.
            let forget = || mesh.take_pair(&id, &machine_id, &machine.node_key, now);
            let account = owner
                .registrant()
                .map(|account| mesh.hashes.account(&account));
            let reserved = match pay_for_discovery(relay, account, size) {
                Ok(reserved) => reserved,
                Err(refusal) => {
                    forget();
                    return fail(&refusal.message());
                }
            };
            if conn.try_send(request).is_err() {
                forget();
                relay.budget.settle(reserved, 0);
                fail("that machine is not answering; try again later");
            }
        }
        ClientMsg::PairReply {
            request_id,
            accept,
            reason,
        } => {
            // Account machines are shared, never paired with.
            let Owner::Machine { id, registrant } = owner else {
                return;
            };
            if is_account(registrant) {
                return;
            }
            let Some(p) = mesh.take_pair(&request_id, id, me, Instant::now()) else {
                return;
            };
            let reason: String = reason.chars().take(PAIR_REASON_MAX).collect();
            if accept {
                let added = mesh
                    .pairs
                    .lock()
                    .expect("pairs")
                    .insert((id.clone(), p.client));
                // Saved before the client hears about it: a pairing the
                // relay could not save is not confirmed.
                let relay = relay.clone();
                let id = id.clone();
                tokio::spawn(async move {
                    let mesh = &relay.mesh;
                    let saved = mesh.persist().await;
                    // One it already had is on disk, and stands.
                    if !saved && added {
                        mesh.pairs
                            .lock()
                            .expect("pairs")
                            .remove(&(id.clone(), p.client));
                    }
                    mesh.changed();
                    let client = mesh
                        .conns
                        .lock()
                        .expect("conns")
                        .get(&p.client)
                        .map(|c| c.tx.clone());
                    if let Some(c) = client {
                        send(
                            &c,
                            &ServerMsg::PairResult {
                                machine_id: id,
                                ok: saved,
                                reason: if saved {
                                    reason
                                } else {
                                    "the relay could not save the pairing; try again".into()
                                },
                            },
                        );
                    }
                });
                return;
            }
            let client = mesh
                .conns
                .lock()
                .expect("conns")
                .get(&p.client)
                .map(|c| c.tx.clone());
            if let Some(c) = client {
                send(
                    &c,
                    &ServerMsg::PairResult {
                        machine_id: id.clone(),
                        ok: accept,
                        reason,
                    },
                );
            }
        }
        // The session itself handles these.
        ClientMsg::Hello { .. } | ClientMsg::Usage { .. } | ClientMsg::Endpoints { .. } => {}
    }
}

/// Answers STUN binding requests on `sock` until it fails.
pub async fn serve_stun(sock: UdpSocket) {
    let mut buf = [0u8; 1500];
    loop {
        let (n, src) = match sock.recv_from(&mut buf).await {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(error = %e, "stun recv");
                continue;
            }
        };
        if let Some(tx) = cua_mesh::stun::parse_request(&buf[..n]) {
            let _ = sock.send_to(&cua_mesh::stun::response(tx, src), src).await;
        }
    }
}

/// `GET /relay/v1/mesh` (admin token): what the coordinator carries.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MeshStatus {
    /// Nodes in the registry.
    pub nodes: usize,
    /// Machines among them.
    pub machines: usize,
    /// Nodes connected now.
    pub connected: usize,
    /// Static pairings.
    pub pairings: usize,
    /// Ciphertext bytes relayed since start.
    pub relayed_bytes: u64,
    /// Relayed packets dropped (not a peer, offline, slow) since start.
    pub dropped: u64,
    /// Mesh streams machines report open now (metered, CUA-1506).
    #[serde(default)]
    pub metered_streams: u64,
    /// Usage reports received since start.
    #[serde(default)]
    pub usage_reports: u64,
    /// Report entries ignored since start (a peer outside the machine's
    /// map, or a user that is not the peer's own).
    #[serde(default)]
    pub usage_rejected: u64,
    /// New mesh sessions refused by an enforced plan's cap.
    pub sessions_refused: u64,
    /// Connects turned away because the node connected too often.
    #[serde(default)]
    pub reconnects_limited: u64,
    /// The UTC month (`YYYY-MM`) the relay's traffic budget counts now. The
    /// budget covers all relayed traffic, tunnels included.
    #[serde(default)]
    pub monthly_period: String,
    /// Bytes the relay forwarded in it.
    #[serde(default)]
    pub monthly_relayed_bytes: u64,
    /// The monthly cap (`0`: unlimited).
    #[serde(default)]
    pub monthly_cap_bytes: u64,
    /// Whether relayed traffic is refused until the next month.
    #[serde(default)]
    pub monthly_cap_reached: bool,
}

/// The coordinator's counters.
pub fn status(relay: &Relay) -> MeshStatus {
    let mesh = &relay.mesh;
    let budget = relay.budget.snapshot();
    let nodes = mesh.nodes.lock().expect("nodes");
    MeshStatus {
        nodes: nodes.len(),
        machines: nodes
            .values()
            .filter(|n| n.kind == NodeKind::Machine)
            .count(),
        connected: mesh.connected(),
        pairings: mesh.pairs.lock().expect("pairs").len(),
        relayed_bytes: mesh.relayed_bytes.load(Ordering::Relaxed),
        dropped: mesh.dropped.load(Ordering::Relaxed),
        metered_streams: mesh.metered_streams.load(Ordering::Relaxed),
        usage_reports: mesh.usage_reports.load(Ordering::Relaxed),
        usage_rejected: mesh.usage_rejected.load(Ordering::Relaxed),
        sessions_refused: mesh.sessions_refused.load(Ordering::Relaxed),
        reconnects_limited: mesh.reconnects_limited.load(Ordering::Relaxed),
        monthly_period: budget.period,
        monthly_relayed_bytes: budget.used_bytes,
        monthly_cap_bytes: budget.cap_bytes,
        monthly_cap_reached: budget.exhausted,
    }
}

/// What `/v1/info` says about the mesh.
pub(crate) fn info(relay: &Relay) -> Option<proto::MeshInfo> {
    relay.config.mesh.enabled.then(|| proto::MeshInfo {
        version: proto::VERSION,
        stun: relay.config.mesh.stun.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusals_log_once_then_a_summary_per_interval() {
        let mesh = MeshState::open(None).unwrap();
        let node = SecretKey::generate().public();
        let other = SecretKey::generate().public();
        let t0 = Instant::now();
        assert_eq!(mesh.limited_log(&node, t0), LimitedLog::First);
        for i in 1..=50 {
            let t = t0 + Duration::from_secs(i);
            assert_eq!(mesh.limited_log(&node, t), LimitedLog::Quiet);
        }
        // Another node has its own first line.
        assert_eq!(mesh.limited_log(&other, t0), LimitedLog::First);
        let t1 = t0 + LIMITED_LOG_INTERVAL;
        assert_eq!(mesh.limited_log(&node, t1), LimitedLog::Summary(50));
        assert_eq!(
            mesh.limited_log(&node, t1 + Duration::from_secs(1)),
            LimitedLog::Quiet
        );
        // A node refused once, then quiet for an interval, gets a first line.
        let t2 = t1 + LIMITED_LOG_INTERVAL * 2;
        assert_eq!(mesh.limited_log(&other, t2), LimitedLog::First);
    }

    #[test]
    fn rejections_are_counted_without_node_labels() {
        let mesh = MeshState::open(None).unwrap();
        let node = SecretKey::generate().public();
        let t0 = Instant::now();
        for _ in 0..MAX_CONNECTS_PER_WINDOW {
            mesh.admit(&node, t0).unwrap();
        }
        for _ in 0..3 {
            assert!(mesh.admit(&node, t0).is_err());
        }
        let text = mesh.metrics();
        assert!(text.contains("# TYPE cua_relay_reconnect_rejected_total counter"));
        assert!(text.contains("\ncua_relay_reconnect_rejected_total 3\n"));
        assert!(!text.contains('{'));
    }

    #[test]
    fn a_node_connecting_too_often_is_told_when_to_retry() {
        let mesh = MeshState::open(None).unwrap();
        let node = SecretKey::generate().public();
        let other = SecretKey::generate().public();
        let t0 = Instant::now();
        for i in 0..MAX_CONNECTS_PER_WINDOW as u64 {
            assert!(mesh.admit(&node, t0 + Duration::from_secs(i)).is_ok());
        }
        // The 11th within the minute: wait until the oldest leaves the window.
        let now = t0 + Duration::from_secs(20);
        let wait = mesh.admit(&node, now).unwrap_err();
        assert_eq!(wait, 41);
        // Refused attempts are not counted: the wait ends on time ...
        assert!(mesh.admit(&node, now + Duration::from_secs(10)).is_err());
        assert!(mesh.admit(&node, t0 + Duration::from_secs(60)).is_ok());
        // ... and one node's loop never limits another.
        assert!(mesh.admit(&other, now).is_ok());
        assert_eq!(mesh.reconnects_limited.load(Ordering::Relaxed), 2);
        // The reason a node reads back is the number of seconds.
        assert_eq!(
            proto::parse_retry_after(&proto::retry_after_reason(wait)),
            Some(41)
        );
    }

    #[test]
    fn the_registry_is_written_compact_and_read_back_and_temps_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relay.mesh.json");
        let stale = dir.path().join(format!(
            ".relay.mesh.json.{}.tmp",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(&stale, vec![b'{'; 4096]).unwrap();
        let storage = Arc::new(Storage::new(Some(dir.path().into()), Default::default()));
        let mesh = MeshState::open_with(Some(path.clone()), storage.clone()).unwrap();
        assert!(!stale.exists(), "an interrupted write's temp is removed");
        let key = SecretKey::generate().public();
        mesh.nodes.lock().unwrap().insert(
            key,
            Node {
                node_key: key,
                disco_key: SecretKey::generate().public(),
                quic_pin: "0".repeat(QUIC_PIN_LEN),
                kind: NodeKind::Machine,
                owner: Owner::Machine {
                    id: "machine-0001".into(),
                    registrant: "account:ada".into(),
                },
                name: "m".into(),
                endpoints: vec![],
                version: 1,
                last_seen: crate::assertion::now_secs(),
                ephemeral: false,
                generation: 0,
                token_sha256: None,
                joining: false,
            },
        );
        mesh.save_now().unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains('\n'), "compact JSON: {raw}");
        let again = MeshState::open(Some(path)).unwrap();
        assert!(again.nodes.lock().unwrap().contains_key(&key));
    }

    #[test]
    fn endpoints_are_not_persisted_and_stale_ones_are_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relay.mesh.json");
        let mesh = MeshState::open(Some(path.clone())).unwrap();
        let day = 86_400;
        let now = crate::assertion::now_secs();
        let ep: SocketAddr = "203.0.113.9:41641".parse().unwrap();
        let mut keys = Vec::new();
        for (name, age_days) in [("fresh", 1u64), ("stale", 10), ("live", 10)] {
            let key = SecretKey::generate().public();
            keys.push(key);
            mesh.nodes.lock().unwrap().insert(
                key,
                Node {
                    node_key: key,
                    disco_key: SecretKey::generate().public(),
                    quic_pin: "0".repeat(QUIC_PIN_LEN),
                    kind: NodeKind::Machine,
                    owner: Owner::Machine {
                        id: format!("machine-{name}"),
                        registrant: "account:ada".into(),
                    },
                    name: name.into(),
                    endpoints: vec![ep],
                    version: 1,
                    last_seen: now - age_days * day,
                    ephemeral: false,
                    generation: 0,
                    token_sha256: None,
                    joining: false,
                },
            );
        }
        // "live" is connected: its old last_seen does not matter.
        let (tx, _rx) = mpsc::channel(1);
        mesh.conns
            .lock()
            .unwrap()
            .insert(keys[2], test_conn(tx, 1, Arc::default()));
        assert_eq!(mesh.forget_stale_endpoints(0), 0);
        assert_eq!(mesh.forget_stale_endpoints(7), 1);
        let nodes = mesh.nodes.lock().unwrap();
        assert!(nodes[&keys[0]].endpoints == vec![ep], "recent keeps them");
        assert!(nodes[&keys[1]].endpoints.is_empty(), "stale loses them");
        assert!(
            nodes[&keys[2]].endpoints == vec![ep],
            "connected keeps them"
        );
        assert_eq!(nodes[&keys[1]].name, "stale", "the registration stays");
        drop(nodes);
        // Nothing the node reported reaches the disk.
        mesh.save_now().unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            !raw.contains("203.0.113.9") && !raw.contains("endpoints"),
            "{raw}"
        );
        // A registry written by an older relay, with endpoints, loads without
        // them.
        let legacy = raw.replacen(
            "\"version\":1",
            "\"endpoints\":[\"203.0.113.9:41641\"],\"version\":1",
            1,
        );
        std::fs::write(&path, legacy).unwrap();
        let again = MeshState::open(Some(path)).unwrap();
        assert!(again
            .nodes
            .lock()
            .unwrap()
            .values()
            .all(|n| n.endpoints.is_empty()));
    }

    /// CUA-2323: while a map recomputation waits on a store (a device or
    /// directory write that is fsyncing), relayed packets still find their
    /// destination: the connection table is not held meanwhile.
    #[test]
    fn a_recomputation_waiting_on_a_store_never_holds_the_connection_table() {
        let relay = Relay::new(crate::server::RelayConfig::default());
        let mesh = relay.mesh.clone();
        let key = SecretKey::generate().public();
        mesh.nodes.lock().unwrap().insert(
            key,
            Node {
                node_key: key,
                disco_key: SecretKey::generate().public(),
                quic_pin: "0".repeat(QUIC_PIN_LEN),
                kind: NodeKind::Machine,
                owner: Owner::Machine {
                    id: "machine-0001".into(),
                    registrant: "account:ada".into(),
                },
                name: "m".into(),
                endpoints: vec![],
                version: 1,
                last_seen: crate::assertion::now_secs(),
                ephemeral: false,
                generation: 0,
                token_sha256: None,
                joining: false,
            },
        );
        let (tx, mut rx) = mpsc::channel(8);
        mesh.conns
            .lock()
            .unwrap()
            .insert(key, test_conn(tx, 1, Arc::default()));
        let held = relay.directory.hold_lock();
        let worker = {
            let relay = relay.clone();
            std::thread::spawn(move || recompute(&relay))
        };
        // The recomputation is now stuck on the directory.
        std::thread::sleep(Duration::from_millis(200));
        assert!(!worker.is_finished(), "it waits on the directory");
        assert!(
            mesh.conns.try_lock().is_ok(),
            "the connection table stays free while it waits"
        );
        drop(held);
        worker.join().unwrap();
        // And the map still goes out once the store answers.
        assert!(matches!(rx.try_recv(), Ok(Message::Text(_))));
        assert!(mesh.conns.lock().unwrap()[&key].netmap.is_some());
    }

    /// A live connection; its owner matters only to joins and revocations.
    fn test_conn(
        tx: mpsc::Sender<Message>,
        generation: u64,
        allowed: Arc<RwLock<HashSet<PublicKey>>>,
    ) -> Conn {
        Conn::new(tx, Owner::Static, generation, allowed)
    }

    fn node(kind: NodeKind, owner: Owner) -> Node {
        Node {
            node_key: SecretKey::generate().public(),
            disco_key: SecretKey::generate().public(),
            quic_pin: "0".repeat(QUIC_PIN_LEN),
            kind,
            owner,
            name: "n".into(),
            endpoints: vec![],
            version: 1,
            last_seen: crate::assertion::now_secs(),
            ephemeral: false,
            generation: 0,
            token_sha256: None,
            joining: false,
        }
    }

    // Plan limits are an optional hosted-relay feature (`hosted`).
    #[cfg(feature = "hosted")]
    #[tokio::test]
    async fn a_mesh_session_past_an_enforced_cap_is_dropped_by_the_machine_never_a_held_one() {
        use crate::meter::{parse_allowances, parse_plan_set, MeterConfig};
        let relay = Relay::new(crate::server::RelayConfig {
            meter: MeterConfig {
                allowances: parse_allowances("free=1/20").unwrap(),
                enforce_plans: parse_plan_set("free"),
                live_after: Duration::ZERO,
                ..MeterConfig::default()
            },
            ..crate::server::RelayConfig::default()
        });
        let mesh = relay.mesh.clone();
        let ada = node(
            NodeKind::Client,
            Owner::Account {
                user: "ada".into(),
                account: "ada".into(),
                email: Some("ada@example.com".into()),
                name: None,
                device: None,
            },
        );
        let mut machines = Vec::new();
        for i in 0..2 {
            let m = node(
                NodeKind::Machine,
                Owner::Machine {
                    id: format!("machine-{i}"),
                    registrant: "static:0".into(),
                },
            );
            mesh.pairs
                .lock()
                .unwrap()
                .insert((format!("machine-{i}"), ada.node_key));
            let allowed: Arc<RwLock<HashSet<PublicKey>>> = Arc::default();
            mesh.conns.lock().unwrap().insert(
                m.node_key,
                test_conn(mpsc::channel(8).0, 1, allowed.clone()),
            );
            mesh.nodes.lock().unwrap().insert(m.node_key, m.clone());
            let usage = MachineUsage {
                mesh: mesh.clone(),
                machine: format!("machine-{i}"),
                peers: HashMap::new(),
                warned: false,
            };
            machines.push((m, allowed, usage));
        }
        mesh.nodes.lock().unwrap().insert(ada.node_key, ada.clone());
        recompute(&relay);
        let report = || {
            vec![proto::PeerUsage {
                peer: ada.node_key,
                user: "ada".into(),
                open: 1,
                live: true,
            }]
        };

        // The first machine's session fits Free's one.
        let (m0, a0, u0) = &mut machines[0];
        u0.apply(&relay, a0, &m0.node_key, report());
        assert_eq!(u0.streams(), 1);
        // A second machine's new session is refused: nothing is metered, and
        // the machine's map (and relay path) no longer has the peer.
        let (m1, a1, u1) = &mut machines[1];
        assert!(a1.read().unwrap().contains(&ada.node_key));
        u1.apply(&relay, a1, &m1.node_key, report());
        assert_eq!(u1.streams(), 0);
        assert_eq!(status(&relay).sessions_refused, 1);
        recompute(&relay);
        assert!(!a1.read().unwrap().contains(&ada.node_key));
        // The held session is never cut: its machine still has the peer.
        let (m0, a0, u0) = &mut machines[0];
        u0.apply(&relay, a0, &m0.node_key, report());
        assert_eq!(u0.streams(), 1);
        assert!(a0.read().unwrap().contains(&ada.node_key));
        // The denial lapses, so the peer can ask again (and is refused again).
        for until in mesh.denied.lock().unwrap().values_mut() {
            *until = Instant::now();
        }
        recompute(&relay);
        assert!(machines[1].1.read().unwrap().contains(&ada.node_key));
    }

    /// A report about a peer whose account is being erased meters nothing and
    /// closes what the peer had open. The other peers' sessions go on.
    #[cfg(feature = "hosted")]
    #[tokio::test]
    async fn a_usage_report_does_not_bring_an_erased_account_back() {
        let relay = Relay::new(crate::server::RelayConfig::default());
        let mesh = relay.mesh.clone();
        let account = |user: &str| Owner::Account {
            user: user.into(),
            account: format!("{user}-account"),
            email: Some(format!("{user}@example.com")),
            name: None,
            device: None,
        };
        let ada = node(NodeKind::Client, account("ada"));
        let bob = node(NodeKind::Client, account("bob"));
        let machine = SecretKey::generate().public();
        let allowed = RwLock::new(HashSet::from([ada.node_key, bob.node_key]));
        for n in [&ada, &bob] {
            mesh.nodes.lock().unwrap().insert(n.node_key, n.clone());
        }
        let mut usage = MachineUsage {
            mesh: mesh.clone(),
            machine: "machine-0".into(),
            peers: HashMap::new(),
            warned: false,
        };
        let report = || {
            [(&ada, "ada"), (&bob, "bob")]
                .map(|(n, user)| proto::PeerUsage {
                    peer: n.node_key,
                    user: user.into(),
                    open: 1,
                    live: true,
                })
                .to_vec()
        };
        let metered = || -> Vec<String> {
            let rows = relay.meter.all();
            rows.into_iter().map(|r| r.user).collect()
        };
        usage.apply(&relay, &allowed, &machine, report());
        assert_eq!(metered(), ["ada", "bob"]);

        // Either id keeps it out.
        for id in ["bob", "bob-account"] {
            let erasing = relay.begin_erase(id);
            erasing.requests_done().await;
            relay.meter.erase_user("bob").await.unwrap();
            usage.apply(&relay, &allowed, &machine, report());
            assert_eq!(metered(), ["ada"], "{id}");
            assert_eq!(usage.streams(), 1, "{id}");
            // No report is left holding it.
            erasing.requests_done().await;
        }
        // Erased: its node is gone, though the machine still names it.
        mesh.erase_account("bob-account", &[]).unwrap();
        usage.apply(&relay, &allowed, &machine, report());
        assert_eq!(metered(), ["ada"]);
    }

    fn machine_record(
        id: &str,
        owner: &str,
        sharing: bool,
        host: Option<&str>,
        allow: &[&str],
        viewers: &[&str],
    ) -> crate::directory::MachineRecord {
        crate::directory::MachineRecord {
            id: id.into(),
            share_label: String::new(),
            name: format!("{id} name"),
            owner: crate::directory::Owner {
                id: owner.into(),
                email: Some(format!("{owner}@example.test")),
                name: None,
            },
            allow: allow.iter().map(|s| (*s).to_owned()).collect(),
            viewers: viewers.iter().map(|s| (*s).to_owned()).collect(),
            sharing,
            stopped_by: None,
            token_sha256: "tok".into(),
            created_at: 1,
            host: host.map(str::to_owned),
            confirmed: true,
            meta: std::collections::BTreeMap::new(),
            hidden_for: Vec::new(),
        }
    }

    fn device_record(
        id: &str,
        account: &str,
        enrolled_until: Option<u64>,
        revoked_at: Option<u64>,
    ) -> crate::devices::DeviceRecord {
        crate::devices::DeviceRecord {
            id: id.into(),
            account: account.into(),
            user: account.into(),
            name: id.into(),
            public_key: "pk".into(),
            created_at: 1,
            enrolled_at: enrolled_until.map(|_| 1),
            enrolled_until,
            enrolled_by: None,
            revoked_at,
            superseded_by: None,
            machine: None,
            strong: true,
            last_seen: None,
            platform: "linux".into(),
            phone: false,
            capabilities: None,
            code_sha256: None,
            code_expires: None,
        }
    }

    /// Reference implementation of peer resolution that walks every node and
    /// queries `relay.machine_role` directly, matching the pre-index logic.
    fn brute_force_peers(
        relay: &Relay,
        target: &Node,
        nodes: &HashMap<PublicKey, Node>,
        online: &HashSet<PublicKey>,
        pairs: &BTreeSet<(String, PublicKey)>,
    ) -> Vec<PeerInfo> {
        let now = crate::assertion::now_secs();
        let dev_ok = |n: &Node| -> bool {
            let Owner::Account { device, .. } = &n.owner else {
                return true;
            };
            if !relay.config.device_enrollment || relay.config.oidc.is_none() {
                return true;
            }
            match device {
                Some(d) => relay
                    .devices
                    .get(d)
                    .is_some_and(|r| r.state(now) == crate::devices::DeviceState::Enrolled),
                None => relay.devices.in_grace(now),
            }
        };
        let role_of = |r: &crate::directory::MachineRecord,
                       who: &Identity,
                       device: Option<&str>| {
            let (role, teams) = relay.machine_role(r, who)?;
            if teams.is_empty() || !relay.config.device_enrollment || relay.config.oidc.is_none() {
                return Some(role);
            }
            device
                .is_some_and(|d| {
                    if relay.org.source() == crate::org_access::TeamsSource::Org {
                        relay.org.cached_device_approved(&who.user, &teams, d)
                    } else {
                        relay.teams.device_approved_any(&teams, &who.account, d)
                    }
                })
                .then_some(role)
        };
        let record_of = |id: &str, registrant: &str| {
            relay.directory.get(id).filter(|r| {
                *registrant == format!("account:{}", r.owner.id) && !relay.directory.is_detached(r)
            })
        };
        let mut out = Vec::new();
        match (&target.owner, target.kind) {
            (Owner::Machine { id, registrant }, NodeKind::Machine) => {
                let record = record_of(id, registrant);
                for c in nodes.values().filter(|c| c.kind == NodeKind::Client) {
                    let device = match &c.owner {
                        Owner::Account { device, .. } => device.as_deref(),
                        _ => None,
                    };
                    let grant = match record
                        .as_ref()
                        .filter(|r| r.sharing && dev_ok(c))
                        .zip(c.identity())
                    {
                        Some((r, who)) => role_of(r, &who, device).map(|role| Grant {
                            user: who.user,
                            account: who.account,
                            email: who.email,
                            name: who.name,
                            role: role.as_str().to_owned(),
                            device: device.map(str::to_owned),
                        }),
                        None => None,
                    };
                    if grant.is_some() {
                        out.push(c.info(online.contains(&c.node_key), grant));
                    } else if !is_account(registrant) && pairs.contains(&(id.clone(), c.node_key)) {
                        out.push(c.info(online.contains(&c.node_key), None));
                    }
                }
                if let Some(r) = record.as_ref().filter(|r| r.host.is_none()) {
                    for m in nodes
                        .values()
                        .filter(|m| m.kind == NodeKind::Machine && m.node_key != target.node_key)
                    {
                        let Owner::Machine {
                            id: other,
                            registrant: theirs,
                        } = &m.owner
                        else {
                            continue;
                        };
                        if theirs != registrant || other == id {
                            continue;
                        }
                        let Some(o) = record_of(other, theirs) else {
                            continue;
                        };
                        if o.owner.id != r.owner.id || o.host.is_some() {
                            continue;
                        }
                        out.push(m.info(
                            online.contains(&m.node_key),
                            Some(Grant {
                                user: r.owner.id.clone(),
                                account: r.owner.id.clone(),
                                email: r.owner.email.clone(),
                                name: Some(o.name.clone()),
                                role: proto::ROLE_MACHINE.to_owned(),
                                device: None,
                            }),
                        ));
                    }
                }
            }
            (_, NodeKind::Client) => {
                let who = target.identity();
                let ok = who.is_none() || dev_ok(target);
                let device = match &target.owner {
                    Owner::Account { device, .. } => device.as_deref(),
                    _ => None,
                };
                for m in nodes.values().filter(|m| m.kind == NodeKind::Machine) {
                    let Owner::Machine { id, registrant } = &m.owner else {
                        continue;
                    };
                    let allowed = if registrant.starts_with("account:") {
                        ok && who.as_ref().is_some_and(|who| {
                            record_of(id, registrant)
                                .is_some_and(|r| r.sharing && role_of(&r, who, device).is_some())
                        })
                    } else {
                        pairs.contains(&(id.clone(), target.node_key))
                    };
                    if allowed {
                        out.push(m.info(online.contains(&m.node_key), None));
                    }
                }
            }
            _ => {}
        }
        out.sort_by_key(|p| p.node_key);
        out
    }

    fn populate_base_nodes(relay: &Relay) -> HashSet<PublicKey> {
        let now = crate::assertion::now_secs();
        let future = now + 3600;
        relay
            .devices
            .insert_for_test(device_record("dev-ada", "ada", Some(future), None));
        relay
            .devices
            .insert_for_test(device_record("dev-bob", "bob", Some(future), None));
        relay
            .devices
            .insert_for_test(device_record("dev-carol", "carol", Some(future), None));
        relay.devices.insert_for_test(device_record(
            "dev-revoked",
            "ada",
            Some(future),
            Some(now.saturating_sub(10)),
        ));
        relay.devices.insert_for_test(device_record(
            "dev-expired",
            "ada",
            Some(now.saturating_sub(10)),
            None,
        ));

        relay.directory.insert_for_test(machine_record(
            "m-ada-host1",
            "ada",
            true,
            None,
            &["BobUser", "CAROL@EXAMPLE.TEST"],
            &["carol-acct"],
        ));
        relay.directory.insert_for_test(machine_record(
            "m-ada-host2",
            "ada",
            false,
            None,
            &["bob"],
            &[],
        ));
        relay.directory.insert_for_test(machine_record(
            "m-ada-space",
            "ada",
            true,
            Some("m-ada-host1"),
            &["bob@example.test"],
            &[],
        ));
        relay
            .directory
            .insert_for_test(machine_record("m-moved", "ada", true, None, &[], &[]));
        relay
            .directory
            .insert_for_test(machine_record("m-dave", "dave", true, None, &[], &[]));

        let all = vec![
            node(
                NodeKind::Machine,
                Owner::Machine {
                    id: "m-ada-host1".into(),
                    registrant: "account:ada".into(),
                },
            ),
            node(
                NodeKind::Machine,
                Owner::Machine {
                    id: "m-ada-host2".into(),
                    registrant: "account:ada".into(),
                },
            ),
            node(
                NodeKind::Machine,
                Owner::Machine {
                    id: "m-ada-space".into(),
                    registrant: "account:ada".into(),
                },
            ),
            // Joined for an account that no longer owns the id: reaches nobody.
            node(
                NodeKind::Machine,
                Owner::Machine {
                    id: "m-moved".into(),
                    registrant: "account:prior".into(),
                },
            ),
            node(
                NodeKind::Machine,
                Owner::Machine {
                    id: "m-dave".into(),
                    registrant: "account:dave".into(),
                },
            ),
            node(
                NodeKind::Machine,
                Owner::Machine {
                    id: "m-static".into(),
                    registrant: "static:0".into(),
                },
            ),
            node(
                NodeKind::Client,
                Owner::Account {
                    user: "ada".into(),
                    account: "ada".into(),
                    email: Some("ada@example.test".into()),
                    name: Some("Ada".into()),
                    device: Some("dev-ada".into()),
                },
            ),
            node(
                NodeKind::Client,
                Owner::Account {
                    user: "BobUser".into(),
                    account: "bob".into(),
                    email: Some("BOB@example.test".into()),
                    name: None,
                    device: Some("dev-bob".into()),
                },
            ),
            // Same lowercase user id but different case (must NOT match case-sensitive allow).
            node(
                NodeKind::Client,
                Owner::Account {
                    user: "bobuser".into(),
                    account: "bob2".into(),
                    email: Some(String::new()),
                    name: None,
                    device: Some("dev-bob".into()),
                },
            ),
            // Overlap between `allow` (email) and `viewers` (account): viewers wins.
            node(
                NodeKind::Client,
                Owner::Account {
                    user: "carol".into(),
                    account: "carol-acct".into(),
                    email: Some("carol@example.test".into()),
                    name: None,
                    device: Some("dev-carol".into()),
                },
            ),
            node(
                NodeKind::Client,
                Owner::Account {
                    user: "ada".into(),
                    account: "ada".into(),
                    email: None,
                    name: None,
                    device: Some("dev-revoked".into()),
                },
            ),
            node(
                NodeKind::Client,
                Owner::Account {
                    user: "ada".into(),
                    account: "ada".into(),
                    email: None,
                    name: None,
                    device: Some("dev-expired".into()),
                },
            ),
            node(
                NodeKind::Client,
                Owner::Account {
                    user: "ada".into(),
                    account: "ada".into(),
                    email: None,
                    name: None,
                    device: None,
                },
            ),
            node(NodeKind::Client, Owner::Static),
            node(NodeKind::Client, Owner::Static),
        ];

        let static_paired = all[all.len() - 2].node_key;
        relay
            .mesh
            .pairs
            .lock()
            .unwrap()
            .insert(("m-static".into(), static_paired));
        let mut online = HashSet::new();
        let mut nodes = relay.mesh.nodes.lock().unwrap();
        for (i, n) in all.into_iter().enumerate() {
            if i % 2 == 0 {
                online.insert(n.node_key);
            }
            nodes.insert(n.node_key, n);
        }
        online
    }

    fn assert_indexed_matches_brute_force(relay: &Relay, online: &HashSet<PublicKey>) {
        let nodes = relay.mesh.nodes.lock().unwrap().clone();
        let pairs = relay.mesh.pairs.lock().unwrap().clone();
        let inputs = MapInputs::gather(relay, &nodes, &pairs);
        for n in nodes.values() {
            let got = peers_for(&inputs, n, &nodes, online, &pairs);
            let want = brute_force_peers(relay, n, &nodes, online, &pairs);
            assert_eq!(got, want, "mismatch for node {:?} {:?}", n.kind, n.owner);
        }
    }

    #[test]
    fn an_empty_first_netmap_is_delivered_once() {
        let relay = Relay::new(crate::server::RelayConfig::default());
        let mesh = relay.mesh.clone();
        let client = node(
            NodeKind::Client,
            Owner::Account {
                user: "solo".into(),
                account: "solo".into(),
                email: None,
                name: None,
                device: None,
            },
        );
        let key = client.node_key;
        mesh.nodes.lock().unwrap().insert(key, client);
        let (tx, mut rx) = mpsc::channel(4);
        mesh.conns
            .lock()
            .unwrap()
            .insert(key, test_conn(tx, 1, Arc::default()));

        recompute(&relay);
        let Message::Text(raw) = rx.try_recv().expect("initial empty netmap") else {
            panic!("expected text frame");
        };
        let msg: ServerMsg = serde_json::from_str(&raw).unwrap();
        assert_eq!(msg, ServerMsg::Netmap { peers: Vec::new() });
        assert!(mesh.conns.lock().unwrap()[&key].netmap.is_some());
        recompute(&relay);
        assert!(rx.try_recv().is_err(), "no duplicate map when unchanged");
    }

    #[test]
    fn full_queue_defers_netmap_and_retries_without_dropping_it() {
        let relay = Relay::new(crate::server::RelayConfig::default());
        let mesh = relay.mesh.clone();
        let client = node(
            NodeKind::Client,
            Owner::Account {
                user: "ada".into(),
                account: "ada".into(),
                email: None,
                name: None,
                device: None,
            },
        );
        let key = client.node_key;
        mesh.nodes.lock().unwrap().insert(key, client);
        let (tx, mut rx) = mpsc::channel(1);
        // Saturate the outbound queue with a relayed packet.
        tx.try_send(Message::Binary(vec![1, 2, 3].into())).unwrap();
        mesh.conns
            .lock()
            .unwrap()
            .insert(key, test_conn(tx, 1, Arc::default()));

        recompute(&relay);
        assert_eq!(
            mesh.conns.lock().unwrap()[&key].netmap,
            None,
            "deferred map must not be marked delivered"
        );
        let metrics = mesh.metrics();
        assert!(metrics.contains("\ncua_relay_mesh_netmap_deferred_total 1\n"));
        assert!(!metrics.contains('{'));

        // Drain the queued packet; the next pass delivers the initial netmap.
        assert!(matches!(rx.try_recv(), Ok(Message::Binary(_))));
        recompute(&relay);
        let Message::Text(raw) = rx.try_recv().expect("retried netmap") else {
            panic!("expected text frame");
        };
        assert_eq!(
            serde_json::from_str::<ServerMsg>(&raw).unwrap(),
            ServerMsg::Netmap { peers: Vec::new() }
        );
        assert!(mesh.conns.lock().unwrap()[&key].netmap.is_some());
    }

    #[test]
    fn disconnect_release_preserves_a_newer_generation_node() {
        let relay = Relay::new(crate::server::RelayConfig::default());
        let mesh = relay.mesh.clone();
        let owner = Owner::Account {
            user: "ada".into(),
            account: "ada".into(),
            email: None,
            name: None,
            device: None,
        };
        let mut first = node(NodeKind::Client, owner.clone());
        first.ephemeral = true;
        first.generation = 1;
        let key = first.node_key;
        mesh.nodes.lock().unwrap().insert(key, first.clone());

        // Session 2 registers the same key in `nodes` before inserting into `conns`.
        let mut second = first;
        second.generation = 2;
        mesh.nodes.lock().unwrap().insert(key, second);

        // Session 1 exits while Session 2 is still awaiting persist/welcome.
        assert!(!mesh.release_node(&key, &owner, true, 1));
        assert_eq!(
            mesh.nodes.lock().unwrap().get(&key).map(|n| n.generation),
            Some(2),
            "newer generation node stays in registry"
        );

        // Session 2 enters `conns` and receives its initial netmap.
        let (tx, mut rx) = mpsc::channel(4);
        mesh.conns
            .lock()
            .unwrap()
            .insert(key, test_conn(tx, 2, Arc::default()));
        recompute(&relay);
        assert!(matches!(rx.try_recv(), Ok(Message::Text(_))));

        // When Session 2 itself disconnects with no successor, it is forgotten
        // without marking the persisted registry dirty.
        assert!(!mesh.release_node(&key, &owner, true, 2));
        assert!(!mesh.nodes.lock().unwrap().contains_key(&key));
        assert!(!mesh.conns.lock().unwrap().contains_key(&key));
    }

    #[tokio::test]
    async fn stalled_client_kicks_recompute_only_on_first_deferral_and_resets_after_delivery() {
        async fn take_kick(mesh: &MeshState) -> bool {
            tokio::select! {
                biased;
                () = mesh.kick.notified() => true,
                () = std::future::ready(()) => false,
            }
        }

        let relay = Relay::new(crate::server::RelayConfig::default());
        let mesh = relay.mesh.clone();
        let client = node(
            NodeKind::Client,
            Owner::Account {
                user: "ada".into(),
                account: "ada".into(),
                email: None,
                name: None,
                device: None,
            },
        );
        let key = client.node_key;
        mesh.nodes.lock().unwrap().insert(key, client);
        let (tx, mut rx) = mpsc::channel(1);
        tx.try_send(Message::Binary(vec![1].into())).unwrap();
        mesh.conns
            .lock()
            .unwrap()
            .insert(key, test_conn(tx.clone(), 1, Arc::default()));
        assert!(!take_kick(&mesh).await);

        // First deferral transitions `false -> true` and schedules one retry.
        recompute(&relay);
        assert!(take_kick(&mesh).await, "first deferral kicks recompute");
        assert!(mesh.conns.lock().unwrap()[&key].netmap_deferred);
        assert_eq!(mesh.conns.lock().unwrap()[&key].netmap, None);

        // Subsequent deferral while still full must not re-kick `changed()`.
        recompute(&relay);
        assert!(
            !take_kick(&mesh).await,
            "persistently full queue must not re-kick recompute"
        );
        assert!(mesh.conns.lock().unwrap()[&key].netmap_deferred);

        // Once the queue drains and delivery succeeds, `netmap_deferred` resets.
        assert!(matches!(rx.try_recv(), Ok(Message::Binary(_))));
        recompute(&relay);
        assert!(!take_kick(&mesh).await);
        assert!(matches!(rx.try_recv(), Ok(Message::Text(_))));
        assert!(!mesh.conns.lock().unwrap()[&key].netmap_deferred);
        assert!(mesh.conns.lock().unwrap()[&key].netmap.is_some());

        // A later netmap change hitting a full queue triggers one retry again.
        let machine = node(
            NodeKind::Machine,
            Owner::Machine {
                id: "m-ada".into(),
                registrant: "account:ada".into(),
            },
        );
        relay
            .directory
            .insert_for_test(machine_record("m-ada", "ada", true, None, &[], &[]));
        mesh.nodes.lock().unwrap().insert(machine.node_key, machine);
        tx.try_send(Message::Binary(vec![2].into())).unwrap();

        recompute(&relay);
        assert!(
            take_kick(&mesh).await,
            "deferral after successful delivery kicks recompute once"
        );
        recompute(&relay);
        assert!(!take_kick(&mesh).await);
    }

    #[test]
    fn release_node_hands_generation_back_to_surviving_live_connection() {
        let relay = Relay::new(crate::server::RelayConfig::default());
        let mesh = relay.mesh.clone();

        // 1. Ephemeral account client: Session 2 aborts before `conns.insert`,
        // then Session 1 disconnects and cleanly removes the node.
        let account_owner = Owner::Account {
            user: "ada".into(),
            account: "ada".into(),
            email: None,
            name: None,
            device: None,
        };
        for (owner, ephemeral) in [(account_owner.clone(), true), (Owner::Static, false)] {
            let mut s1 = node(NodeKind::Client, owner.clone());
            s1.ephemeral = ephemeral;
            s1.generation = 1;
            let key = s1.node_key;
            mesh.nodes.lock().unwrap().insert(key, s1.clone());
            let (tx, _rx) = mpsc::channel(2);
            mesh.conns
                .lock()
                .unwrap()
                .insert(key, Conn::new(tx, owner.clone(), 1, Arc::default()));
            let mut s2 = s1;
            s2.generation = 2;
            mesh.nodes.lock().unwrap().insert(key, s2);

            assert!(!mesh.release_node(&key, &owner, ephemeral, 2));
            assert_eq!(
                mesh.nodes.lock().unwrap().get(&key).map(|n| n.generation),
                Some(1),
                "ownership returns to surviving connection"
            );
            assert!(!mesh.release_node(&key, &owner, ephemeral, 1));
            assert!(
                !mesh.nodes.lock().unwrap().contains_key(&key),
                "non-persisted node removed once surviving session exits"
            );
            assert!(!mesh.conns.lock().unwrap().contains_key(&key));
        }

        // 2. Persistent account client: Session 1 updates `last_seen` on exit.
        let mut p1 = node(NodeKind::Client, account_owner.clone());
        p1.ephemeral = false;
        p1.generation = 1;
        p1.last_seen = 1;
        let pkey = p1.node_key;
        mesh.nodes.lock().unwrap().insert(pkey, p1.clone());
        let (tx, _rx) = mpsc::channel(2);
        mesh.conns.lock().unwrap().insert(
            pkey,
            Conn::new(tx, account_owner.clone(), 1, Arc::default()),
        );
        let mut p2 = p1;
        p2.generation = 2;
        p2.last_seen = 1;
        mesh.nodes.lock().unwrap().insert(pkey, p2);

        assert!(!mesh.release_node(&pkey, &account_owner, false, 2));
        assert_eq!(
            mesh.nodes.lock().unwrap().get(&pkey).map(|n| n.generation),
            Some(1)
        );
        assert!(
            mesh.release_node(&pkey, &account_owner, false, 1),
            "persisted node reports last_seen update"
        );
        assert!(mesh.nodes.lock().unwrap()[&pkey].last_seen > 1);
    }

    #[test]
    fn eviction_clears_allowed_set_immediately() {
        let issuer = crate::oidc::testing::FakeIssuer::new("https://auth.test/realms/cua");
        let mut cfg = crate::server::RelayConfig {
            oidc: Some(Arc::new(crate::oidc::OidcValidator::with_jwks(
                crate::oidc::OidcConfig::new("https://auth.test/realms/cua"),
                issuer.jwks(),
            ))),
            device_enrollment: true,
            ..crate::server::RelayConfig::default()
        };
        cfg.device_policy.grace_secs = 0;
        let relay = Relay::new(cfg);
        let mesh = relay.mesh.clone();
        let now = crate::assertion::now_secs();
        let future = now + 3600;
        relay
            .devices
            .insert_for_test(device_record("dev-ada", "ada", Some(future), None));
        relay
            .directory
            .insert_for_test(machine_record("m-ada", "ada", true, None, &[], &[]));

        let machine = node(
            NodeKind::Machine,
            Owner::Machine {
                id: "m-ada".into(),
                registrant: "account:ada".into(),
            },
        );
        let mkey = machine.node_key;
        mesh.nodes.lock().unwrap().insert(mkey, machine);

        // 1. Device revocation clears `allowed` even when `conn.tx` is full.
        let owner = Owner::Account {
            user: "ada".into(),
            account: "ada".into(),
            email: None,
            name: None,
            device: Some("dev-ada".into()),
        };
        let c1 = node(NodeKind::Client, owner.clone());
        let k1 = c1.node_key;
        mesh.nodes.lock().unwrap().insert(k1, c1);
        let (tx1, mut rx1) = mpsc::channel(1);
        let allowed1: Arc<RwLock<HashSet<PublicKey>>> = Arc::default();
        mesh.conns
            .lock()
            .unwrap()
            .insert(k1, test_conn(tx1.clone(), 1, allowed1.clone()));
        recompute(&relay);
        assert!(allowed1.read().unwrap().contains(&mkey));
        assert!(matches!(rx1.try_recv(), Ok(Message::Text(_))));
        tx1.try_send(Message::Binary(vec![9].into())).unwrap();

        relay.devices.insert_for_test(device_record(
            "dev-ada",
            "ada",
            Some(future),
            Some(now.saturating_sub(1)),
        ));
        recompute(&relay);
        assert!(allowed1.read().unwrap().is_empty());
        assert!(!mesh.conns.lock().unwrap().contains_key(&k1));
        assert!(matches!(rx1.try_recv(), Ok(Message::Binary(_))));
        assert!(rx1.try_recv().is_err(), "close frame could not enqueue");

        // 2. Session expiry clears `allowed` even when `conn.tx` is full.
        relay
            .devices
            .insert_for_test(device_record("dev-ada", "ada", Some(future), None));
        let c2 = node(NodeKind::Client, owner);
        let k2 = c2.node_key;
        mesh.nodes.lock().unwrap().insert(k2, c2);
        let (tx2, mut rx2) = mpsc::channel(1);
        let allowed2: Arc<RwLock<HashSet<PublicKey>>> = Arc::default();
        let connected_at = Instant::now();
        mesh.conns.lock().unwrap().insert(
            k2,
            Conn {
                since: connected_at,
                ..test_conn(tx2.clone(), 1, allowed2.clone())
            },
        );
        recompute(&relay);
        assert!(allowed2.read().unwrap().contains(&mkey));
        assert!(matches!(rx2.try_recv(), Ok(Message::Text(_))));
        tx2.try_send(Message::Binary(vec![9].into())).unwrap();

        recompute_at(
            &relay,
            connected_at + MAX_ACCOUNT_SESSION + Duration::from_secs(1),
        );
        assert!(allowed2.read().unwrap().is_empty());
        assert!(!mesh.conns.lock().unwrap().contains_key(&k2));
        assert!(matches!(rx2.try_recv(), Ok(Message::Binary(_))));
        assert!(rx2.try_recv().is_err(), "close frame could not enqueue");
    }

    #[test]
    fn endpoints_only_mark_stale_for_persisted_nodes() {
        let relay = Relay::new(crate::server::RelayConfig::default());
        let mesh = relay.mesh.clone();
        let ep: SocketAddr = "203.0.113.10:41641".parse().unwrap();
        let acct = Owner::Account {
            user: "ada".into(),
            account: "ada".into(),
            email: None,
            name: None,
            device: None,
        };
        let mach = Owner::Machine {
            id: "m-1".into(),
            registrant: "static:0".into(),
        };

        let cases = [
            (NodeKind::Client, acct.clone(), true, false, false),
            (NodeKind::Machine, mach.clone(), true, false, false),
            (NodeKind::Client, Owner::Static, false, false, false),
            (NodeKind::Client, Owner::Static, true, true, false),
            (NodeKind::Client, Owner::Static, false, true, true),
            (NodeKind::Client, acct, false, false, true),
            (NodeKind::Machine, mach, false, false, true),
        ];
        for (kind, owner, ephemeral, paired, expect_stale) in cases {
            let mut n = node(kind, owner.clone());
            n.ephemeral = ephemeral;
            let key = n.node_key;
            mesh.nodes.lock().unwrap().insert(key, n);
            if paired {
                mesh.pairs.lock().unwrap().insert(("m-1".into(), key));
            }
            mesh.stale.store(false, Ordering::Relaxed);
            assert!(change_endpoints(&relay, &key, vec![ep], Instant::now()).is_none());
            assert_eq!(mesh.nodes.lock().unwrap()[&key].endpoints, vec![ep]);
            assert_eq!(
                mesh.stale.load(Ordering::Relaxed),
                expect_stale,
                "kind={kind:?} ephemeral={ephemeral} paired={paired}"
            );
        }

        // Missing node does not mark stale either.
        let ghost = SecretKey::generate().public();
        mesh.stale.store(false, Ordering::Relaxed);
        assert!(change_endpoints(&relay, &ghost, vec![ep], Instant::now()).is_none());
        assert!(!mesh.stale.load(Ordering::Relaxed));
    }

    /// Every change goes to all peers: past the limit the latest endpoints
    /// wait, on this connection or the next, and none is lost.
    #[tokio::test]
    async fn endpoints_change_only_so_often_and_the_last_ones_arrive() {
        let relay = Relay::new(crate::server::RelayConfig::default());
        let n = node(NodeKind::Client, Owner::Static);
        let key = n.node_key;
        relay.mesh.nodes.lock().unwrap().insert(key, n);
        let told = || relay.mesh.nodes.lock().unwrap()[&key].endpoints.clone();
        let at = |port: usize| vec![SocketAddr::from(([203, 0, 113, 10], port as u16))];
        let t0 = Instant::now();
        let many = at(1).repeat(MAX_ENDPOINTS + 1);
        assert!(change_endpoints(&relay, &key, many, t0).is_none());
        assert_eq!(told().len(), MAX_ENDPOINTS);
        for port in 2..=MAX_ENDPOINT_CHANGES_PER_WINDOW {
            assert!(change_endpoints(&relay, &key, at(port), t0).is_none());
            // The same again is no change: peers hear nothing, and it is free.
            relay.mesh.kick.notified().await;
            assert!(change_endpoints(&relay, &key, at(port), t0).is_none());
            let kicked = futures_util::poll!(std::pin::pin!(relay.mesh.kick.notified()));
            assert!(kicked.is_pending());
        }
        let last = told();
        let later = change_endpoints(&relay, &key, at(1000), t0).expect("one too many");
        assert_eq!(told(), last);
        assert!(later.at > t0 && later.at <= t0 + CONNECT_WINDOW + Duration::from_secs(1));
        assert!(change_endpoints(&relay, &key, later.endpoints, later.at).is_none());
        assert_eq!(told(), at(1000));
    }

    /// The identity provider lets its users choose their display name: in a
    /// network map it is cut like a node's own.
    #[test]
    fn a_long_account_name_is_cut_in_the_network_map() {
        let relay = Relay::new(crate::server::RelayConfig::default());
        let record = machine_record("m-ada", "ada", true, None, &[], &[]);
        relay.directory.insert_for_test(record);
        let machine = Owner::Machine {
            id: "m-ada".into(),
            registrant: "account:ada".into(),
        };
        let client = Owner::Account {
            user: "ada".into(),
            account: "ada".into(),
            email: None,
            name: Some("\u{1F980}".repeat(5000)),
            device: None,
        };
        let (machine, client) = (
            node(NodeKind::Machine, machine),
            node(NodeKind::Client, client),
        );
        let (tx, mut rx) = mpsc::channel(1);
        let conn = test_conn(tx, 1, Arc::default());
        relay
            .mesh
            .conns
            .lock()
            .unwrap()
            .insert(machine.node_key, conn);
        for n in [machine, client] {
            relay.mesh.nodes.lock().unwrap().insert(n.node_key, n);
        }
        recompute(&relay);
        let Ok(Message::Text(map)) = rx.try_recv() else {
            panic!("no map");
        };
        let ServerMsg::Netmap { peers } = serde_json::from_str(map.as_str()).unwrap() else {
            panic!("{map}");
        };
        let name = peers[0].grant.as_ref().unwrap().name.as_deref().unwrap();
        assert_eq!(name.chars().count(), NAME_MAX);
    }

    /// A registry written before pins were checked may hold anything.
    #[test]
    fn a_stored_node_without_a_real_pin_is_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relay.mesh.json");
        let mesh = MeshState::open(Some(path.clone())).unwrap();
        let owner = Owner::Machine {
            id: "machine-0001".into(),
            registrant: "account:ada".into(),
        };
        let (good, mut bad) = (
            node(NodeKind::Machine, owner.clone()),
            node(NodeKind::Machine, owner),
        );
        bad.quic_pin = "x".repeat(60_000);
        let kept = good.node_key;
        for n in [good, bad] {
            mesh.nodes.lock().unwrap().insert(n.node_key, n);
        }
        mesh.save_now().unwrap();
        let again = MeshState::open(Some(path)).unwrap();
        let nodes = again.nodes.lock().unwrap();
        assert_eq!(nodes.keys().collect::<Vec<_>>(), [&kept]);
    }

    /// A client pairs again (it reinstalled, or lost the answer) while the
    /// registry cannot be written.
    #[tokio::test(start_paused = true)]
    async fn a_failed_save_keeps_the_pairing_a_client_already_had() {
        let dir = tempfile::tempdir().unwrap();
        // No saver runs: every save times out.
        let relay = Relay::new(crate::server::RelayConfig {
            state_file: Some(dir.path().join("state.json")),
            ..crate::server::RelayConfig::default()
        });
        let mesh = relay.mesh.clone();
        let owner = Owner::Machine {
            id: "m-1".into(),
            registrant: "static:0".into(),
        };
        let machine = SecretKey::generate().public();
        let (tx, _rx) = mpsc::channel(4);
        for had in [true, false] {
            let client = SecretKey::generate().public();
            let pair = ("m-1".to_owned(), client);
            if had {
                mesh.pairs.lock().unwrap().insert(pair.clone());
            }
            let (client_tx, mut answers) = mpsc::channel(4);
            mesh.conns
                .lock()
                .unwrap()
                .insert(client, test_conn(client_tx, 1, Arc::default()));
            let now = Instant::now();
            let request_id = mesh
                .hold_pair(
                    PendingPair {
                        client,
                        source: PairSource::Node(client),
                        machine_id: "m-1".into(),
                        machine_key: machine,
                        expires: now + PAIR_ANSWER_WITHIN,
                    },
                    now,
                )
                .unwrap();
            control(
                &relay,
                &machine,
                &owner,
                &PairSource::Node(machine),
                &mut Bucket::full(PAIRING_BURST, Instant::now()),
                &tx,
                ClientMsg::PairReply {
                    request_id,
                    accept: true,
                    reason: String::new(),
                },
            );
            let Some(Message::Text(answer)) = answers.recv().await else {
                panic!("no answer");
            };
            assert!(answer.contains("could not save"), "{answer}");
            assert_eq!(mesh.pairs.lock().unwrap().contains(&pair), had);
        }
    }

    #[test]
    fn indexed_peers_match_brute_force_with_enrollment_and_grace() {
        let issuer = crate::oidc::testing::FakeIssuer::new("https://auth.test/realms/cua");
        for grace_secs in [0u64, 3600] {
            let mut cfg = crate::server::RelayConfig {
                oidc: Some(Arc::new(crate::oidc::OidcValidator::with_jwks(
                    crate::oidc::OidcConfig::new("https://auth.test/realms/cua"),
                    issuer.jwks(),
                ))),
                device_enrollment: true,
                ..crate::server::RelayConfig::default()
            };
            cfg.device_policy.grace_secs = grace_secs;
            let relay = Relay::new(cfg);
            let online = populate_base_nodes(&relay);
            assert_indexed_matches_brute_force(&relay, &online);
        }
    }

    #[cfg(feature = "hosted")]
    #[test]
    fn indexed_peers_match_brute_force_for_orgs_and_teams() {
        use crate::org_access::{AccessAnswer, OrgAccessConfig, TeamsSource};
        use crate::teams::{
            DeviceApproval, Grant as TeamGrant, Member, Team, TeamDevice, TeamRole,
        };

        let issuer = crate::oidc::testing::FakeIssuer::new("https://auth.test/realms/cua");
        let oidc = Arc::new(crate::oidc::OidcValidator::with_jwks(
            crate::oidc::OidcConfig::new("https://auth.test/realms/cua"),
            issuer.jwks(),
        ));

        // 1. TeamsSource::Org + team_only_sharing.
        let relay = Relay::new(crate::server::RelayConfig {
            oidc: Some(oidc.clone()),
            device_enrollment: true,
            org_access: OrgAccessConfig {
                source: TeamsSource::Org,
                team_only_sharing: true,
                ..OrgAccessConfig::default()
            },
            ..crate::server::RelayConfig::default()
        });
        let online = populate_base_nodes(&relay);
        // Hide bob's direct share on ada's space; carol stays allowed via org-view.
        relay.org.insert_share_for_test("ada", "bob", false);
        relay.org.insert_share_for_test("ada", "BobUser", false);
        relay
            .org
            .insert_share_for_test("ada", "bob@example.test", false);
        relay.org.insert_share_for_test("ada", "carol-acct", false);
        relay.org.insert_share_for_test("ada", "carol", false);
        relay
            .org
            .insert_share_for_test("ada", "carol@example.test", false);
        // Owner membership for ada on m-ada-space in org-view and org-edit,
        // and for dave on m-dave in org-view (missing owner in org-orphan).
        let member = AccessAnswer {
            member: true,
            ..AccessAnswer::default()
        };
        relay
            .org
            .insert_cached_for_test("ada", "org-view", "m-ada-space", "", member.clone());
        relay
            .org
            .insert_cached_for_test("ada", "org-edit", "m-ada-space", "", member.clone());
        relay
            .org
            .insert_cached_for_test("dave", "org-view", "m-dave", "", member);
        // carol has viewer-only on m-ada-space, with approved device.
        relay.org.insert_cached_for_test(
            "carol",
            "org-view",
            "m-ada-space",
            "dev-carol",
            AccessAnswer {
                member: true,
                machine_in_org: true,
                machine_role: Some("viewer".into()),
                device_approved: true,
                ..AccessAnswer::default()
            },
        );
        // BobUser has viewer + editor on m-ada-space (editor wins), approved on org-edit.
        relay.org.insert_cached_for_test(
            "BobUser",
            "org-view",
            "m-ada-space",
            "dev-bob",
            AccessAnswer {
                member: true,
                machine_in_org: true,
                machine_role: Some("viewer".into()),
                device_approved: false,
                ..AccessAnswer::default()
            },
        );
        relay.org.insert_cached_for_test(
            "BobUser",
            "org-edit",
            "m-ada-space",
            "dev-bob",
            AccessAnswer {
                member: true,
                machine_in_org: true,
                machine_role: Some("editor".into()),
                device_approved: true,
                ..AccessAnswer::default()
            },
        );
        // BobUser has org-orphan on m-dave without owner membership (must be denied).
        relay.org.insert_cached_for_test(
            "BobUser",
            "org-orphan",
            "m-dave",
            "dev-bob",
            AccessAnswer {
                member: true,
                machine_in_org: true,
                device_approved: true,
                ..AccessAnswer::default()
            },
        );
        // ada has m-dave via org-view, but device not approved (must be denied).
        relay.org.insert_cached_for_test(
            "ada",
            "org-view",
            "m-dave",
            "dev-ada",
            AccessAnswer {
                member: true,
                machine_in_org: true,
                device_approved: false,
                ..AccessAnswer::default()
            },
        );
        assert_indexed_matches_brute_force(&relay, &online);

        // 2. TeamsSource::File with grants, wrong owner and first-match device approval.
        let relay = Relay::new(crate::server::RelayConfig {
            oidc: Some(oidc),
            device_enrollment: true,
            org_access: OrgAccessConfig {
                source: TeamsSource::File,
                ..OrgAccessConfig::default()
            },
            ..crate::server::RelayConfig::default()
        });
        let online = populate_base_nodes(&relay);
        let mut grants = std::collections::BTreeMap::new();
        grants.insert(
            "m-dave".into(),
            TeamGrant {
                owner: "dave".into(),
                os: None,
                added_at: 1,
            },
        );
        // Stale grant with wrong owner must be ignored.
        grants.insert(
            "m-ada-space".into(),
            TeamGrant {
                owner: "someone-else".into(),
                os: None,
                added_at: 1,
            },
        );
        relay.teams.insert_team_for_test(Team {
            id: "team-1".into(),
            name: "t1".into(),
            created_at: 1,
            members: vec![
                Member {
                    account: "bob".into(),
                    email: None,
                    name: None,
                    role: TeamRole::Member,
                    joined_at: 1,
                },
                Member {
                    account: "carol-acct".into(),
                    email: None,
                    name: None,
                    role: TeamRole::Member,
                    joined_at: 1,
                },
            ],
            invites: Vec::new(),
            machines: vec!["m-dave".into(), "m-ada-space".into()],
            grants,
            devices: vec![
                // bob approved
                TeamDevice {
                    account: "bob".into(),
                    email: None,
                    device: "dev-bob".into(),
                    name: "b".into(),
                    state: DeviceApproval::Approved,
                    requested_at: 1,
                    decided_by: None,
                    decided_at: None,
                },
                // carol pending first, approved second -> first-match semantics keeps Pending
                TeamDevice {
                    account: "carol-acct".into(),
                    email: None,
                    device: "dev-carol".into(),
                    name: "c".into(),
                    state: DeviceApproval::Pending,
                    requested_at: 1,
                    decided_by: None,
                    decided_at: None,
                },
                TeamDevice {
                    account: "carol-acct".into(),
                    email: None,
                    device: "dev-carol".into(),
                    name: "c".into(),
                    state: DeviceApproval::Approved,
                    requested_at: 2,
                    decided_by: None,
                    decided_at: None,
                },
            ],
            audit: Vec::new(),
        });
        assert_indexed_matches_brute_force(&relay, &online);
    }

    #[cfg(feature = "hosted")]
    #[test]
    fn recompute_scales_under_many_nodes_and_cached_org_entries() {
        use crate::org_access::{AccessAnswer, OrgAccessConfig, TeamsSource};

        let issuer = crate::oidc::testing::FakeIssuer::new("https://auth.test/realms/cua");
        let relay = Relay::new(crate::server::RelayConfig {
            oidc: Some(Arc::new(crate::oidc::OidcValidator::with_jwks(
                crate::oidc::OidcConfig::new("https://auth.test/realms/cua"),
                issuer.jwks(),
            ))),
            device_enrollment: true,
            org_access: OrgAccessConfig {
                source: TeamsSource::Org,
                team_only_sharing: true,
                ..OrgAccessConfig::default()
            },
            ..crate::server::RelayConfig::default()
        });
        let future = crate::assertion::now_secs() + 3600;
        let mut nodes = relay.mesh.nodes.lock().unwrap();
        for i in 0..1_000usize {
            let acct = format!("acct-{i}");
            let mid = format!("machine-{i:04}");
            let dev = format!("dev-{i:04}");
            relay
                .devices
                .insert_for_test(device_record(&dev, &acct, Some(future), None));
            relay.directory.insert_for_test(machine_record(
                &mid,
                &acct,
                true,
                Some("host-root"),
                &[],
                &[],
            ));
            let m = node(
                NodeKind::Machine,
                Owner::Machine {
                    id: mid,
                    registrant: format!("account:{acct}"),
                },
            );
            let c = node(
                NodeKind::Client,
                Owner::Account {
                    user: acct.clone(),
                    account: acct,
                    email: None,
                    name: None,
                    device: Some(dev),
                },
            );
            nodes.insert(m.node_key, m);
            nodes.insert(c.node_key, c);
        }
        // Fresh client with 0 peers.
        relay
            .devices
            .insert_for_test(device_record("dev-solo", "solo", Some(future), None));
        let solo = node(
            NodeKind::Client,
            Owner::Account {
                user: "solo".into(),
                account: "solo".into(),
                email: None,
                name: None,
                device: Some("dev-solo".into()),
            },
        );
        let solo_key = solo.node_key;
        nodes.insert(solo_key, solo);
        let sample_keys: Vec<PublicKey> = nodes.keys().take(200).copied().collect();
        drop(nodes);

        for i in 0..2_000usize {
            relay.org.insert_cached_for_test(
                &format!("acct-{}", i % 1_000),
                &format!("org-{}", i % 50),
                &format!("machine-{:04}", (i + 7) % 1_000),
                "",
                AccessAnswer {
                    member: false,
                    machine_in_org: false,
                    ..AccessAnswer::default()
                },
            );
        }

        let mut receivers = Vec::new();
        {
            let mut conns = relay.mesh.conns.lock().unwrap();
            for key in sample_keys.into_iter().chain(std::iter::once(solo_key)) {
                if conns.contains_key(&key) {
                    continue;
                }
                let (tx, rx) = mpsc::channel(4);
                conns.insert(key, test_conn(tx, 1, Arc::default()));
                receivers.push((key, rx));
            }
        }

        let started = Instant::now();
        recompute(&relay);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "indexed recompute took {elapsed:?}"
        );
        let (_, solo_rx) = receivers
            .iter_mut()
            .find(|(k, _)| *k == solo_key)
            .expect("solo receiver");
        let Message::Text(raw) = solo_rx.try_recv().expect("solo initial netmap") else {
            panic!("expected text frame");
        };
        assert_eq!(
            serde_json::from_str::<ServerMsg>(&raw).unwrap(),
            ServerMsg::Netmap { peers: Vec::new() }
        );
        assert!(relay
            .mesh
            .metrics()
            .contains("\n# TYPE cua_relay_mesh_recompute_duration_seconds gauge\n"));
    }

    fn who(account: &str) -> Identity {
        node(NodeKind::Client, client_of(account, None))
            .identity()
            .unwrap()
    }

    fn client_of(account: &str, device: Option<&str>) -> Owner {
        Owner::Account {
            user: account.into(),
            account: account.into(),
            email: None,
            name: None,
            device: device.map(str::to_owned),
        }
    }

    /// A registered client that went offline `age` seconds ago.
    fn offline(relay: &Relay, owner: Owner, age: u64) -> PublicKey {
        let mut n = node(NodeKind::Client, owner);
        n.last_seen -= age;
        let key = n.node_key;
        relay.mesh.nodes.lock().unwrap().insert(key, n);
        key
    }

    fn connect_all(relay: &Relay, keys: &[PublicKey]) {
        for key in keys {
            let (tx, _) = mpsc::channel(1);
            let conn = test_conn(tx, 1, Arc::default());
            relay.mesh.conns.lock().unwrap().insert(*key, conn);
        }
    }

    fn register(relay: &Relay, node: Node) -> Result<Registered, Refusal> {
        let Owner::Account { account, .. } = &node.owner else {
            panic!("an account client");
        };
        let joining = Joining {
            owner: node.owner.clone(),
            token_sha256: None,
            ticket: Some(JoinTicket::new(&relay.mesh, &who(account))),
        };
        register_node(relay, &joining, node)
    }

    fn known(relay: &Relay, key: &PublicKey) -> bool {
        relay.mesh.nodes.lock().unwrap().contains_key(key)
    }

    #[test]
    fn a_full_account_replaces_its_longest_offline_client() {
        let relay = Relay::new(crate::server::RelayConfig::default());
        let other = offline(&relay, client_of("bob", None), 9_000);
        let connected = offline(&relay, client_of("ada", None), 8_000);
        connect_all(&relay, &[connected]);
        let oldest = offline(&relay, client_of("ada", None), 7_000);
        let next = offline(&relay, client_of("ada", None), 6_000);
        for _ in 3..MAX_CLIENTS_PER_ACCOUNT {
            offline(&relay, client_of("ada", None), 10);
        }
        let new = node(NodeKind::Client, client_of("ada", None));
        let key = new.node_key;
        assert!(register(&relay, new.clone()).unwrap().fresh);
        assert!(known(&relay, &key) && !known(&relay, &oldest));
        assert!(known(&relay, &connected), "a connected node stays");
        assert!(known(&relay, &next) && known(&relay, &other));
        let count = || relay.mesh.nodes.lock().unwrap().len();
        assert_eq!(count(), MAX_CLIENTS_PER_ACCOUNT + 1);
        // The same key again takes no other slot.
        assert!(!register(&relay, new).unwrap().fresh);
        assert_eq!(count(), MAX_CLIENTS_PER_ACCOUNT + 1);
        assert!(known(&relay, &next));
    }

    #[test]
    fn an_account_with_every_client_in_use_is_refused_a_new_one() {
        let relay = Relay::new(crate::server::RelayConfig::default());
        let keys: Vec<PublicKey> = (0..MAX_CLIENTS_PER_ACCOUNT)
            .map(|_| offline(&relay, client_of("ada", None), 10))
            .collect();
        // One of them has joined but is not live yet.
        connect_all(&relay, &keys[1..]);
        let mut joining = relay.mesh.nodes.lock().unwrap();
        joining.get_mut(&keys[0]).unwrap().joining = true;
        drop(joining);
        for ephemeral in [false, true] {
            let mut new = node(NodeKind::Client, client_of("ada", None));
            new.ephemeral = ephemeral;
            assert_eq!(register(&relay, new).err().unwrap(), Refusal::ACCOUNT_LIMIT);
        }
        assert!(keys.iter().all(|k| known(&relay, k)));
        assert_eq!(relay.mesh.nodes.lock().unwrap().len(), keys.len());
        // Its own nodes and other accounts still get in.
        let back = relay.mesh.nodes.lock().unwrap()[&keys[5]].clone();
        assert!(register(&relay, back).is_ok());
        assert!(register(&relay, node(NodeKind::Client, client_of("bob", None))).is_ok());
    }

    #[test]
    fn a_full_device_replaces_only_its_own_clients() {
        let relay = Relay::new(crate::server::RelayConfig::default());
        let laptop = offline(&relay, client_of("ada", Some("laptop")), 9_000);
        let mut phone: Vec<PublicKey> = (0..MAX_CLIENTS_PER_DEVICE as u64)
            .map(|i| offline(&relay, client_of("ada", Some("phone")), 5_000 - i))
            .collect();
        let new = node(NodeKind::Client, client_of("ada", Some("phone")));
        phone.push(new.node_key);
        register(&relay, new).unwrap();
        assert!(!known(&relay, &phone[0]) && known(&relay, &phone[1]));
        assert!(known(&relay, &laptop));
        connect_all(&relay, &phone[1..]);
        let refused = register(
            &relay,
            node(NodeKind::Client, client_of("ada", Some("phone"))),
        );
        assert_eq!(refused.err().unwrap(), Refusal::DEVICE_LIMIT);
        assert!(known(&relay, &laptop));
    }

    #[test]
    fn a_node_is_in_use_from_its_registration_until_it_leaves() {
        let relay = Relay::new(crate::server::RelayConfig::default());
        let new = node(NodeKind::Client, client_of("ada", None));
        let (key, owner) = (new.node_key, new.owner.clone());
        let joining = |r: &Relay| r.mesh.nodes.lock().unwrap()[&key].joining;
        let generation = register(&relay, new.clone()).unwrap().generation;
        assert!(joining(&relay));
        assert!(relay.mesh.release_node(&key, &owner, false, generation));
        assert!(!joining(&relay));
        let generation = register(&relay, new).unwrap().generation;
        let join = Joining {
            owner: owner.clone(),
            token_sha256: None,
            ticket: Some(JoinTicket::new(&relay.mesh, &who("ada"))),
        };
        let (tx, _rx) = mpsc::channel(1);
        let conn = Conn::new(tx, owner, generation, Arc::default());
        assert!(go_live(&relay, &join, key, conn).is_ok());
        assert!(!joining(&relay));
    }

    #[test]
    fn an_account_adds_only_so_many_nodes_a_minute() {
        let relay = Relay::new(crate::server::RelayConfig::default());
        let new = || node(NodeKind::Client, client_of("ada", None));
        let first = new();
        register(&relay, first.clone()).unwrap();
        for _ in 1..MAX_NEW_NODES_PER_WINDOW {
            register(&relay, new()).unwrap();
        }
        let refused = register(&relay, new()).err().unwrap();
        assert_eq!(refused, Refusal::TOO_MANY_NEW);
        assert_eq!(
            proto::parse_retry_after(refused.reason),
            Some(CONNECT_WINDOW.as_secs())
        );
        let count = relay.mesh.nodes.lock().unwrap().len();
        assert_eq!(count, MAX_NEW_NODES_PER_WINDOW);
        // Known nodes, one-off clients (never stored) and other accounts are
        // not held up.
        register(&relay, first).unwrap();
        let mut one_off = new();
        one_off.ephemeral = true;
        register(&relay, one_off).unwrap();
        register(&relay, node(NodeKind::Client, client_of("bob", None))).unwrap();
    }

    #[test]
    fn an_accounts_connects_are_limited_whatever_its_keys() {
        let mesh = MeshState::open(None).unwrap();
        let t0 = Instant::now();
        for _ in 0..MAX_ACCOUNT_CONNECTS_PER_WINDOW {
            mesh.admit_account("ada", t0).unwrap();
        }
        assert_eq!(mesh.admit_account("ada", t0), Err(61));
        assert!(mesh.admit_account("bob", t0).is_ok());
        assert!(mesh.admit_account("ada", t0 + CONNECT_WINDOW).is_ok());
    }

    #[test]
    fn a_registry_over_the_account_limit_is_trimmed_when_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relay.mesh.json");
        let relay = Relay::new(crate::server::RelayConfig::default());
        let old: Vec<PublicKey> = (0..5)
            .map(|_| offline(&relay, client_of("ada", None), 5_000))
            .collect();
        for _ in 0..MAX_CLIENTS_PER_ACCOUNT {
            offline(&relay, client_of("ada", None), 10);
        }
        let bob = offline(&relay, client_of("bob", None), 9_000);
        let json = relay.mesh.encode().unwrap();
        std::fs::write(&path, json).unwrap();
        let mesh = MeshState::open(Some(path)).unwrap();
        let nodes = mesh.nodes.lock().unwrap();
        assert_eq!(nodes.len(), MAX_CLIENTS_PER_ACCOUNT + 1);
        assert!(nodes.contains_key(&bob));
        assert!(old.iter().all(|k| !nodes.contains_key(k)));
    }

    fn pair_from(source: &PairSource, client: PublicKey, now: Instant) -> PendingPair {
        PendingPair {
            client,
            source: source.clone(),
            machine_id: "machine-0001".into(),
            machine_key: client,
            expires: now + PAIR_ANSWER_WITHIN,
        }
    }

    #[test]
    fn one_client_cannot_use_up_the_pairing_requests() {
        let mesh = MeshState::open(None).unwrap();
        let now = Instant::now();
        let key = || SecretKey::generate().public();
        let source = |ip: &str| PairSource::new(&Owner::Static, Some(ip.parse().unwrap()), key());
        // One node, then one /64 with a new key and address each time.
        let greedy = key();
        for _ in 0..MAX_PENDING_PAIRS_PER_NODE {
            let p = pair_from(&source("2001:db8::1"), greedy, now);
            mesh.hold_pair(p, now).unwrap();
        }
        let p = pair_from(&source("2001:db8::1"), greedy, now);
        assert!(mesh.hold_pair(p, now).is_err());
        for i in MAX_PENDING_PAIRS_PER_NODE..MAX_PENDING_PAIRS_PER_SOURCE {
            let p = pair_from(&source(&format!("2001:db8::{i:x}:1")), key(), now);
            mesh.hold_pair(p, now).unwrap();
        }
        let p = pair_from(&source("2001:db8::ffff"), key(), now);
        assert!(mesh.hold_pair(p, now).is_err());
        // Others still pair, up to the relay's own limit.
        let mut held = MAX_PENDING_PAIRS_PER_SOURCE;
        for i in 0.. {
            let from = source(&format!("198.51.{}.{}", i / 250, i % 250));
            if mesh.hold_pair(pair_from(&from, key(), now), now).is_err() {
                break;
            }
            held += 1;
        }
        assert_eq!(held, MAX_PENDING_PAIRS);
        // What nobody answered in time makes room.
        let later = now + PAIR_ANSWER_WITHIN;
        let p = pair_from(&source("2001:db8::1"), greedy, later);
        assert!(mesh.hold_pair(p, later).is_ok());
        assert_eq!(mesh.pending.lock().unwrap().len(), 1);
    }

    #[test]
    fn pairing_requests_count_against_the_account_or_the_network() {
        let key = SecretKey::generate().public();
        let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
        let of = |ip| PairSource::new(&Owner::Static, ip, key);
        assert_eq!(of(ip("2001:db8:0:1::1")), of(ip("2001:db8:0:1:ffff::2")));
        assert_ne!(of(ip("2001:db8:0:1::1")), of(ip("2001:db8:0:2::1")));
        assert_ne!(of(ip("198.51.100.1")), of(ip("198.51.100.2")));
        assert_eq!(of(None), PairSource::Node(key));
        assert_eq!(
            PairSource::new(&client_of("ada", None), ip("198.51.100.1"), key),
            PairSource::Account("ada".into())
        );
    }

    #[test]
    fn only_the_asked_machine_takes_a_pairing_request_and_in_time() {
        let mesh = MeshState::open(None).unwrap();
        let now = Instant::now();
        let machine = SecretKey::generate().public();
        let other = SecretKey::generate().public();
        let id = mesh
            .hold_pair(pair_from(&PairSource::Node(machine), machine, now), now)
            .unwrap();
        assert!(mesh.take_pair(&id, "machine-0002", &machine, now).is_none());
        assert!(mesh.take_pair(&id, "machine-0001", &other, now).is_none());
        let late = now + PAIR_ANSWER_WITHIN;
        assert!(mesh
            .take_pair(&id, "machine-0001", &machine, late)
            .is_none());
        assert!(mesh
            .take_pair("other", "machine-0001", &machine, now)
            .is_none());
        // None of those used it up; the right answer does.
        assert!(mesh.take_pair(&id, "machine-0001", &machine, now).is_some());
        assert!(mesh.take_pair(&id, "machine-0001", &machine, now).is_none());
    }

    /// Packets may be 64 KiB, so a node that stops reading is bounded by the
    /// bytes it makes the relay hold, not only by their number.
    #[tokio::test]
    async fn a_node_that_stops_reading_holds_a_bounded_number_of_bytes() {
        let relay = Relay::new(crate::server::RelayConfig::default());
        let src = SecretKey::generate().public();
        let dst = SecretKey::generate().public();
        let allowed = Arc::new(RwLock::new(HashSet::from([dst])));
        let (tx, mut rx) = mpsc::channel(QUEUE);
        relay
            .mesh
            .conns
            .lock()
            .unwrap()
            .insert(dst, test_conn(tx, 1, allowed.clone()));
        let packet = vec![0u8; proto::MAX_RELAY_PACKET];
        let frame = proto::frame(proto::FRAME_SEND, &dst, &packet);
        let (src_tx, _src_rx) = mpsc::channel(QUEUE);
        let mut sender = Sender::new(src, SecretKey::generate().public(), src_tx);
        for _ in 0..QUEUE {
            relay_packet(&relay, &mut sender, &allowed, &frame);
        }
        let mut queued = 0;
        while let Ok(Message::Binary(b)) = rx.try_recv() {
            queued += b.len();
        }
        assert!(queued >= proto::MAX_RELAY_PACKET, "nothing was relayed");
        assert!(queued <= 4 << 20, "{queued} bytes queued");
    }

    /// A relay whose budget is used up, and a pair of connected nodes.
    struct Capped {
        _dir: tempfile::TempDir,
        clock: crate::clock::Clock,
        relay: Relay,
        sender: Sender,
        disco: SecretKey,
        to_sender: mpsc::Receiver<Message>,
        dst: PublicKey,
        to_dst: mpsc::Receiver<Message>,
        allowed: Arc<RwLock<HashSet<PublicKey>>>,
    }

    /// A relay with a monthly cap of which `used` is used, its clock and the
    /// directory of its count.
    fn capped(cap: u64, used: u64) -> (tempfile::TempDir, crate::clock::Clock, Relay) {
        let dir = tempfile::tempdir().unwrap();
        let clock = crate::clock::Clock::default();
        let file = dir.path().join("egress.json");
        let month = crate::clock::period_of(clock.unix_secs());
        let count = format!(r#"{{"period":"{month}","relayed_bytes":{used}}}"#);
        std::fs::write(&file, count).unwrap();
        let relay = Relay::new(crate::server::RelayConfig {
            monthly_cap_bytes: cap,
            egress_file: Some(file),
            egress_clock: clock.clone(),
            ..crate::server::RelayConfig::default()
        });
        (dir, clock, relay)
    }

    /// An account's connected machine, which its clients peer with.
    struct Hosted {
        relay: Relay,
        account: String,
        rx: mpsc::Receiver<Message>,
    }

    impl Hosted {
        fn new(relay: &Relay, account: &str, clients: usize) -> Self {
            let id = format!("m-{account}");
            let record = machine_record(&id, account, true, None, &[], &[]);
            relay.directory.insert_for_test(record);
            let registrant = format!("account:{account}");
            let machine = node(NodeKind::Machine, Owner::Machine { id, registrant });
            let key = machine.node_key;
            relay.mesh.nodes.lock().unwrap().insert(key, machine);
            let (tx, rx) = mpsc::channel(8);
            let conn = test_conn(tx, 1, Arc::default());
            relay.mesh.conns.lock().unwrap().insert(key, conn);
            let hosted = Self {
                relay: relay.clone(),
                account: account.into(),
                rx,
            };
            for _ in 0..clients {
                hosted.join();
            }
            hosted
        }

        /// A new client of the account.
        fn join(&self) -> PublicKey {
            let client = node(NodeKind::Client, client_of(&self.account, None));
            let key = client.node_key;
            self.relay.mesh.nodes.lock().unwrap().insert(key, client);
            key
        }

        fn leave(&self, client: &PublicKey) {
            self.relay.mesh.nodes.lock().unwrap().remove(client);
        }

        fn moves(&self, client: &PublicKey, port: u16) {
            let mut nodes = self.relay.mesh.nodes.lock().unwrap();
            nodes.get_mut(client).unwrap().endpoints =
                vec![SocketAddr::from(([203, 0, 113, 10], port)); MAX_ENDPOINTS];
        }

        /// The map the machine gets now, and its size.
        fn told(&mut self) -> Option<(Vec<PeerInfo>, usize)> {
            recompute(&self.relay);
            let Ok(Message::Text(map)) = self.rx.try_recv() else {
                return None;
            };
            assert!(self.rx.try_recv().is_err(), "more than one map");
            match serde_json::from_str(map.as_str()).unwrap() {
                ServerMsg::Netmap { peers } => Some((peers, map.len())),
                other => panic!("{other:?}"),
            }
        }

        fn names(&mut self, client: &PublicKey) -> Option<bool> {
            let (peers, _) = self.told()?;
            Some(peers.iter().any(|p| p.node_key == *client))
        }
    }

    /// Every map is counted for what it takes, and one that says nothing new
    /// is not sent.
    #[tokio::test]
    async fn network_maps_spend_the_monthly_budget() {
        let (_dir, _, relay) = capped(1 << 30, 0);
        let mut ada = Hosted::new(&relay, "ada", 20);
        let client = ada.join();
        let used = || relay.budget.snapshot().used_bytes;
        let (peers, size) = ada.told().unwrap();
        assert_eq!(peers.len(), 21);
        assert_eq!(used(), egress::wire_bytes(size));
        assert!(ada.told().is_none());
        ada.moves(&client, 1);
        let before = used();
        let (_, size) = ada.told().unwrap();
        assert_eq!(used() - before, egress::wire_bytes(size));
    }

    /// The nodes of one account change without end. The relay sends it so
    /// much and no more, and another account hears of its own changes as if
    /// nothing else went on.
    #[tokio::test]
    async fn one_account_cannot_make_the_relay_send_maps_without_end() {
        let (_dir, clock, relay) = capped(0, 0);
        let mut ada = Hosted::new(&relay, "ada", MAX_CLIENTS_PER_ACCOUNT - 1);
        let client = ada.join();
        let nodes = relay.mesh.nodes.lock().unwrap().clone();
        for (port, key) in (1..).zip(nodes.keys()) {
            ada.moves(key, port);
        }
        let mut sent = 0;
        let mut passes = 0;
        while let Some((_, size)) = {
            ada.moves(&client, 1000 + passes);
            ada.told()
        } {
            sent += size;
            passes += 1;
            assert!(sent < 80 << 20, "no end");
        }
        assert!(sent > 32 << 20, "{sent} is too little for a large account");
        let metrics = relay.mesh.metrics();
        assert!(metrics.contains("\ncua_relay_mesh_netmap_held_total 1\n"));

        let mut bob = Hosted::new(&relay, "bob", 1);
        assert!(bob.told().is_some());
        let his = bob.join();
        assert_eq!(bob.names(&his), Some(true));
        // What takes access away is sent at once, with what waited.
        ada.leave(&client);
        assert_eq!(ada.names(&client), Some(false));
        // The rest when its turn comes.
        let late = ada.join();
        assert_eq!(ada.names(&late), None);
        clock.advance(Duration::from_secs(120));
        assert_eq!(ada.names(&late), Some(true));
    }

    /// Relayed traffic has used the month up. Maps go on for peers that are
    /// new or gone, out of the reserve, and never past the cap; when that is
    /// empty a machine that lost a peer is told that it has none.
    #[tokio::test]
    async fn at_the_monthly_limit_maps_go_on_until_the_cap() {
        const CAP: u64 = 1 << 30;
        let (_dir, _, relay) = capped(CAP, CAP - CAP / 100);
        let used = || relay.budget.snapshot().used_bytes;
        let mut ada = Hosted::new(&relay, "ada", 2);
        let client = ada.join();
        assert_eq!(ada.names(&client), Some(true));
        // Peers that know each other need no map for new endpoints.
        ada.moves(&client, 1);
        assert!(ada.told().is_none());
        let late = ada.join();
        assert_eq!(ada.names(&late), Some(true));
        assert!(used() > CAP - CAP / 100);

        // One account's share is used up long before the reserve is.
        let mut joined = 0;
        while {
            let more = ada.join();
            ada.moves(&more, 2);
            ada.told().is_some()
        } {
            joined += 1;
            assert!(joined < 200, "no end");
        }
        assert!(used() < CAP - CAP / 100 / 10 * 9, "{}", used());
        let mut bob = Hosted::new(&relay, "bob", 1);
        assert!(bob.told().is_some());
        let his = bob.join();
        assert_eq!(bob.names(&his), Some(true));
        ada.leave(&late);
        assert_eq!(ada.names(&late), Some(false));

        // Nothing is left at all.
        spend_all(&relay).await;
        let new = bob.join();
        // What cannot be paid is not written out, however often it is tried.
        let written = || relay.mesh.netmaps_written.load(Ordering::Relaxed);
        let before = written();
        for _ in 0..3 {
            assert_eq!(bob.names(&new), None);
        }
        assert_eq!(written(), before);
        bob.leave(&his);
        let (peers, _) = bob.told().unwrap();
        assert!(peers.is_empty());
        assert!(bob.told().is_none());
        assert!(used() <= CAP);
    }

    /// Uses up all of the budget, the reserve too.
    async fn spend_all(relay: &Relay) {
        loop {
            match relay.budget.reserve(Class::Revocation, 500) {
                Ok(_) => {}
                Err(egress::Refusal::Claiming) => {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                Err(_) => return,
            }
        }
    }

    /// Uses up what is claimed on disk, and asks for more.
    fn spend_claimed(relay: &Relay) {
        while relay.budget.reserve(Class::Data, egress::MAX_CHUNK).is_ok() {}
        while relay.budget.reserve(Class::Data, 1).is_ok() {}
    }

    /// While the disk takes no claims, a machine that lost a peer is told that
    /// it has none, also while the next claim is tried.
    #[cfg(unix)]
    #[tokio::test]
    async fn access_is_taken_away_while_the_disk_fails() {
        let (dir, clock, relay) = capped(1 << 30, 0);
        let file = dir.path().join("egress.json");
        let mut hosts = ["ada", "bob"].map(|account| Hosted::new(&relay, account, 2));
        let gone = hosts.each_ref().map(Hosted::join);
        for (host, gone) in hosts.iter_mut().zip(&gone) {
            assert_eq!(host.names(gone), Some(true));
        }
        // A directory in the file's place: renames onto it fail.
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        spend_claimed(&relay);
        relay.flush_state().await;
        for (host, gone) in hosts.iter_mut().zip(&gone) {
            host.leave(gone);
            let (peers, _) = host.told().expect("told at once");
            assert!(peers.is_empty());
            clock.advance(Duration::from_secs(5));
        }
        // Those who are left come back with the disk.
        std::fs::remove_dir(&file).unwrap();
        assert!(hosts[0].told().is_none());
        relay.flush_state().await;
        let (peers, _) = hosts[0].told().unwrap();
        assert_eq!(peers.len(), 2);
        assert!(peers.iter().all(|p| p.node_key != gone[0]));
    }

    /// A claim under way is waited for, and not for long.
    #[tokio::test]
    async fn access_is_taken_away_while_the_disk_hangs() {
        let (_dir, clock, relay) = capped(1 << 30, 0);
        let mut ada = Hosted::new(&relay, "ada", 2);
        let gone = ada.join();
        assert_eq!(ada.names(&gone), Some(true));
        let _stall = relay.budget.stall();
        spend_claimed(&relay);
        ada.leave(&gone);
        assert!(ada.told().is_none());
        clock.advance(egress::CLAIM_SLOW);
        let (peers, _) = ada.told().expect("told");
        assert!(peers.is_empty());
    }

    /// Maps are paid for and written out while others use the ledger.
    #[tokio::test]
    async fn the_ledger_is_not_locked_while_a_map_is_paid_for() {
        const CAP: u64 = 1 << 30;
        let (_dir, _, relay) = capped(CAP, CAP - CAP / 100);
        let mut ada = Hosted::new(&relay, "ada", 2);
        let looks = Arc::new(AtomicU64::new(0));
        let (mesh, seen) = (relay.mesh.clone(), looks.clone());
        relay.budget.on_look(move |_| {
            assert!(mesh.fair.try_lock().is_ok(), "the ledger is locked");
            seen.fetch_add(1, Ordering::Relaxed);
        });
        assert!(ada.told().is_some());
        assert!(looks.load(Ordering::Relaxed) > 0);
    }

    #[test]
    fn a_map_is_never_larger_than_it_is_paid_for() {
        let long = |c: &str| c.repeat(40);
        let mut peers = vec![];
        for strings in ["a", "\"", "\\", "\n", "\u{1}", "\u{7f}", "é", "\u{2028}"].map(long) {
            for endpoint in [
                "255.255.255.255:65535",
                "[ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff%4294967295]:65535",
            ] {
                peers.push(PeerInfo {
                    node_key: SecretKey::generate().public(),
                    disco_key: SecretKey::generate().public(),
                    quic_pin: strings.clone(),
                    kind: NodeKind::Machine,
                    machine_id: Some(strings.clone()),
                    name: strings.clone(),
                    endpoints: vec![endpoint.parse().unwrap(); 3],
                    online: false,
                    version: u32::MAX,
                    grant: Some(Grant {
                        user: strings.clone(),
                        account: strings.clone(),
                        email: Some(strings.clone()),
                        name: Some(strings.clone()),
                        role: strings.clone(),
                        device: Some(strings.clone()),
                    }),
                });
            }
        }
        let written = |peers: &[PeerInfo]| {
            let peers = peers.to_vec();
            serde_json::to_string(&ServerMsg::Netmap { peers })
                .unwrap()
                .len()
        };
        for n in 0..=peers.len() {
            let (most, is) = (netmap_at_most(&peers[..n]), written(&peers[..n]));
            assert!(is <= most, "{n}: {is} > {most}");
        }
        // And what is paid for first is not far off.
        let real = node(NodeKind::Client, client_of("ada", None)).info(true, None);
        let real = vec![real; 100];
        assert!(netmap_at_most(&real) < written(&real) * 3 / 2);
    }

    /// A packet the budget refuses costs its account nothing.
    #[tokio::test]
    async fn refused_discovery_is_not_charged_to_the_account() {
        let mut c = Capped::new();
        c.sender.account = Some(1);
        spend_all(&c.relay).await;
        let real = c.call_me_maybe(&c.disco);
        for _ in 0..200 {
            c.clock.advance(Duration::from_secs(1));
            assert!(!c.passes(&real));
        }
        let reserve = fair::Reserve {
            period: crate::clock::period_key_of(c.clock.unix_secs()),
            bytes: c.relay.budget.reserve_bytes(),
            shared: true,
        };
        let ledger = c.relay.mesh.fair.lock().unwrap();
        assert!(ledger.may_discover(1, reserve, c.clock.now()));
    }

    /// Discovery goes on at the limit, for each account out of its own share.
    #[tokio::test]
    async fn one_account_cannot_use_up_the_reserve_with_discovery() {
        let mut c = Capped::new();
        let real = c.call_me_maybe(&c.disco);
        let mut passed = [0; 2];
        for (account, passed) in (1..).zip(&mut passed) {
            c.sender.account = Some(account);
            for _ in 0..2000 {
                c.clock.advance(Duration::from_secs(1));
                *passed += usize::from(c.passes(&real));
            }
        }
        assert!(passed[0] > 10 && passed[0] < 100, "{passed:?}");
        assert_eq!(passed[0], passed[1]);
    }

    impl Capped {
        fn new() -> Self {
            const CAP: u64 = 64 << 20;
            let (dir, clock, relay) = capped(CAP, CAP - CAP / 100);
            let dst = SecretKey::generate().public();
            let allowed = Arc::new(RwLock::new(HashSet::from([dst])));
            let (dst_tx, to_dst) = mpsc::channel(QUEUE);
            relay
                .mesh
                .conns
                .lock()
                .unwrap()
                .insert(dst, test_conn(dst_tx, 1, allowed.clone()));
            let (src_tx, to_sender) = mpsc::channel(1);
            let disco = SecretKey::generate();
            Self {
                _dir: dir,
                clock,
                relay,
                sender: Sender::new(SecretKey::generate().public(), disco.public(), src_tx),
                disco,
                to_sender,
                dst,
                to_dst,
                allowed,
            }
        }

        /// Sends `packet`; whether it reached the other node.
        fn passes(&mut self, packet: &[u8]) -> bool {
            let frame = proto::frame(proto::FRAME_SEND, &self.dst, packet);
            relay_packet(&self.relay, &mut self.sender, &self.allowed, &frame);
            self.to_dst.try_recv().is_ok()
        }

        fn call_me_maybe(&self, from: &SecretKey) -> Vec<u8> {
            cua_mesh::disco::Sealer::new(from, &SecretKey::generate().public()).seal(
                &cua_mesh::disco::Message::CallMeMaybe {
                    endpoints: vec!["198.51.100.10:41641".parse().unwrap(); 32],
                },
            )
        }
    }

    #[tokio::test]
    async fn at_the_monthly_limit_only_real_discovery_passes() {
        let mut c = Capped::new();
        assert!(!c.passes(&[4; 100]));
        let real = c.call_me_maybe(&c.disco);
        assert!(c.passes(&real));
        // Bulk data that starts like a discovery packet.
        let mut bulk = real.clone();
        bulk.resize(60_000, 7);
        assert!(!c.passes(&bulk));
        // Another node's disco key.
        let other = c.call_me_maybe(&SecretKey::generate());
        assert!(!c.passes(&other));
        // The right shape, at a rate no node needs.
        let passed = (0..200).filter(|_| c.passes(&real)).count();
        assert!(passed < DISCOVERY_BURST as usize, "{passed} passed");
        c.clock.advance(Duration::from_secs(5));
        assert!(c.passes(&real));
    }

    #[tokio::test]
    async fn a_node_is_told_why_now_and_then_and_never_the_totals() {
        let mut c = Capped::new();
        // Its queue is full: the notice is not lost, only later.
        c.sender.tx.try_send(text(&ServerMsg::Pong)).unwrap();
        assert!(!c.passes(&[4; 100]));
        assert!(c.to_sender.try_recv().is_ok());
        assert!(!c.passes(&[4; 100]));
        let Ok(Message::Text(t)) = c.to_sender.try_recv() else {
            panic!("no notice");
        };
        let sent: serde_json::Value = serde_json::from_str(t.as_str()).unwrap();
        let mut keys: Vec<_> = sent.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["code", "message", "resets_at", "type"]);
        assert_eq!(sent["code"], egress::LIMIT_REACHED);
        assert!(!c.passes(&[4; 100]));
        assert!(c.to_sender.try_recv().is_err());
        c.clock.advance(UNAVAILABLE_NOTICE_EVERY);
        assert!(!c.passes(&[4; 100]));
        assert!(c.to_sender.try_recv().is_ok());
        // The next month relays again, once its first claim is saved.
        c.clock.advance(Duration::from_secs(32 * 86_400));
        assert_eq!(c.relay.budget.check(), Ok(()));
        c.relay.flush_state().await;
        assert!(c.passes(&[4; 100]));
    }

    /// A pairing request is passed on whole, so it may carry a proof and
    /// nothing else, and not without end.
    #[tokio::test]
    async fn pairing_requests_carry_no_bulk_data() {
        let c = Capped::new();
        let me = SecretKey::generate().public();
        let (tx, mut rx) = mpsc::channel(1);
        let mut pairing = Bucket::full(PAIRING_BURST, Instant::now());
        let mut answer = |proof: String| {
            control(
                &c.relay,
                &me,
                &Owner::Static,
                &PairSource::Node(me),
                &mut pairing,
                &tx,
                ClientMsg::Pair {
                    machine_id: "machine-0001".into(),
                    ts: 0,
                    proof,
                },
            );
            match rx.try_recv() {
                Ok(Message::Text(t)) => t.to_string(),
                other => panic!("no answer: {other:?}"),
            }
        };
        for bad in ["x".repeat(60_000), "z".repeat(64), String::new()] {
            let said = answer(bad);
            assert!(said.contains("malformed") && said.len() < 200, "{said}");
        }
        // Malformed ones count too.
        for _ in 3..PAIRING_BURST as usize {
            assert!(answer("0".repeat(64)).contains("not on the mesh"));
        }
        assert!(answer("0".repeat(64)).contains("too many pairing requests"));
    }

    /// A packet its destination has no room for costs no budget.
    #[tokio::test]
    async fn a_dropped_packet_is_not_charged() {
        let mut c = Capped::new();
        c.clock.advance(Duration::from_secs(32 * 86_400));
        let (tx, _rx) = mpsc::channel(1);
        tx.try_send(text(&ServerMsg::Pong)).unwrap();
        let conn = test_conn(tx, 2, c.allowed.clone());
        c.relay.mesh.conns.lock().unwrap().insert(c.dst, conn);
        assert!(!c.passes(&[4; 100]));
        assert_eq!(c.relay.budget.snapshot().used_bytes, 0);
    }

    /// The largest packet, as it is queued.
    const LARGEST: usize = proto::MAX_RELAY_PACKET + FRAME_HEAD;

    #[test]
    fn nodes_that_do_not_read_share_one_limit_and_spare_those_that_do() {
        let all = Arc::default();
        let held = || Arc::<AtomicUsize>::clone(&all).load(Ordering::Relaxed);
        let stalled: Vec<_> = (0..QUEUES_BYTES / QUEUE_BYTES + 8)
            .map(|_| {
                let queued = Queued::new(&all);
                std::iter::from_fn(|| queued.packet(LARGEST)).collect::<Vec<_>>()
            })
            .collect();
        assert!(held() <= QUEUES_BYTES + stalled.len() * QUEUE_SHARE_BYTES);
        assert!(held() + LARGEST > QUEUES_BYTES);
        // A node that takes its packets goes on as before, also with the
        // largest ones.
        let reads = Queued::new(&all);
        for _ in 0..1000 {
            let packet = reads.packet(LARGEST).expect("room for a node that reads");
            drop(packet.with(vec![0; LARGEST]));
        }
        assert_eq!(reads.packets.load(Ordering::Relaxed), 0);
        // Connections that end give back what they never sent.
        drop(stalled);
        assert_eq!(held(), 0);
    }

    /// Every change in an account makes a new map for each of its nodes: one
    /// that stopped reading used to be queued all of them.
    #[tokio::test]
    async fn a_node_that_stops_reading_is_queued_one_network_map() {
        let relay = Relay::new(crate::server::RelayConfig::default());
        let client = node(NodeKind::Client, client_of("ada", None));
        let key = client.node_key;
        relay.mesh.nodes.lock().unwrap().insert(key, client);
        let (tx, mut rx) = mpsc::channel(QUEUE);
        let conn = test_conn(tx, 1, Arc::default());
        relay.mesh.conns.lock().unwrap().insert(key, conn);
        let another_machine = |n: usize| {
            let id = format!("m-ada-{n}");
            let record = machine_record(&id, "ada", true, None, &[], &[]);
            relay.directory.insert_for_test(record);
            let registrant = "account:ada".into();
            let machine = node(NodeKind::Machine, Owner::Machine { id, registrant });
            let mut nodes = relay.mesh.nodes.lock().unwrap();
            nodes.insert(machine.node_key, machine);
        };
        let peers = |message: &Message| {
            let Message::Text(json) = message else {
                panic!("not a map");
            };
            match serde_json::from_str(json.as_str()).unwrap() {
                ServerMsg::Netmap { peers } => peers.len(),
                other => panic!("{other:?}"),
            }
        };
        recompute(&relay);
        for n in 1..=5 {
            another_machine(n);
            recompute(&relay);
        }
        let first = rx.try_recv().unwrap();
        assert_eq!(peers(&first), 0);
        assert!(rx.try_recv().is_err(), "only one was queued");
        // Once it is sent, the newest goes out.
        drop(first);
        recompute(&relay);
        assert_eq!(peers(&rx.try_recv().unwrap()), 5);
    }
}
