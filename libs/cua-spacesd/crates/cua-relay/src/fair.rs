// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Fair use of the monthly budget ([`crate::egress`]) by what the mesh
//! coordinator sends of its own: network maps, and discovery packets once
//! relayed traffic stopped.
//!
//! A map names every peer of a node, and is sent whole whenever one of them
//! changes. So an account with many nodes that keep changing makes the relay
//! send far more than the nodes say themselves. Every map is charged to the
//! budget, and [`Ledger`] decides when one is sent:
//!
//! - **Lanes.** What a map costs is charged to a [`Lane`]: the account that
//!   owns the machine side of what changed, and the account on the other
//!   side. Each lane has its own pace ([`MAP_BURST`], [`MAP_PER_SEC`]), so an
//!   account that keeps changing delays what others hear about it, and never
//!   what they hear about themselves or anyone else. An account's lanes with
//!   others have a pace together too ([`PARTNERS`] times that of one).
//! - **What waits.** Past its pace, a lane's new peers, endpoints and names
//!   wait, and go out together in one map. A map that takes access away does
//!   not wait, nor does the first one of a connection, which may: a machine
//!   must not go on serving a peer it lost. They are charged, so what waits
//!   then waits longer. A lane that used up as much again that way is left
//!   out of its maps until its turn comes: the same peers are gone with less
//!   to send.
//! - **At the monthly limit** maps live on the budget's reserve. Peers that
//!   know each other exchange endpoints in discovery packets, so a map goes
//!   out only for peers that are new, changed or gone, and each lane has a
//!   share of the reserve ([`MAP_SHARE`]) for the rest of the month.
//!
//! - **A map that names nobody** is as small as the welcome before it, and is
//!   not charged. So access can be taken away even when nothing else can be
//!   sent.
//!
//! The shares are kept in memory: a relay that restarts hands them out again.

use std::collections::{BTreeSet, HashMap};
use std::hash::{BuildHasher, Hash as _, Hasher as _, RandomState};
use std::time::Instant;

use cua_mesh::proto::{NodeKind, PeerInfo};
use cua_mesh::PublicKey;

/// Map bytes a lane may send at once. All maps of a full account, each node
/// with many endpoints, are about 20 MiB.
const MAP_BURST: f64 = (64 << 20) as f64;
/// Map bytes a second a lane gets back.
const MAP_PER_SEC: f64 = (32 << 10) as f64;
/// How many lanes' worth an account's lanes with others have together.
const PARTNERS: f64 = 8.0;
/// A lane's share of the reserve, for maps: one part in this many.
const MAP_SHARE: u64 = 200;
/// An account's share of the reserve, for discovery packets.
const DISCOVERY_SHARE: u64 = 20;
/// Lanes remembered before the idle ones are forgotten.
const MAX_LANES: usize = 4096;

/// Whose change a map is sent for: the (hashed) account or static token that
/// owns the machine, and that of its peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct Lane {
    owner: u64,
    other: u64,
}

/// What a node was told about one peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Told {
    lane: Lane,
    /// Hash of all but what `moves` covers.
    fixed: u64,
    /// Hash of its endpoints and whether it is online.
    moves: u64,
    /// How much its role may do.
    rank: u8,
}

/// What a node's network map says, to compare the next one with.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Map {
    /// The node's own account.
    own: Lane,
    peers: HashMap<PublicKey, Told>,
}

/// What changed from one map to the next.
#[derive(Debug, PartialEq, Eq)]
struct Change {
    /// The connection has had no map.
    first: bool,
    /// More than endpoints and who is online.
    peers: bool,
    /// The lanes of what changed.
    lanes: BTreeSet<Lane>,
    /// The lanes that lost a peer, or some of its access.
    taken: BTreeSet<Lane>,
}

/// Hashes what maps are compared by. Seeded, so nobody can look for a change
/// that goes unnoticed.
#[derive(Debug, Default)]
pub(crate) struct Hashes(RandomState);

impl Hashes {
    /// The map `peers` of a `kind` node of the account `me`, whose peers'
    /// own accounts `of` names. A static relay's client has none (`None`): it
    /// goes with the machine it is paired with.
    pub(crate) fn map(
        &self,
        kind: NodeKind,
        me: Option<u64>,
        peers: &[PeerInfo],
        of: impl Fn(&PublicKey) -> Option<u64>,
    ) -> Map {
        let own = me.unwrap_or_default();
        let told = |p: &PeerInfo| {
            let theirs = of(&p.node_key);
            let (owner, other) = match kind {
                NodeKind::Machine => (own, theirs.unwrap_or(own)),
                NodeKind::Client => {
                    let owner = theirs.unwrap_or(own);
                    (owner, me.unwrap_or(owner))
                }
            };
            Told {
                lane: Lane { owner, other },
                fixed: self.fixed(p),
                moves: self.0.hash_one((&p.endpoints, p.online)),
                rank: p.grant.as_ref().map_or(0, |g| match g.role.as_str() {
                    "viewer" => 1,
                    "shared" => 2,
                    "owner" => 3,
                    _ => 0,
                }),
            }
        };
        Map {
            own: Lane {
                owner: own,
                other: own,
            },
            peers: peers.iter().map(|p| (p.node_key, told(p))).collect(),
        }
    }

    /// An account or static token, by its registrant name.
    pub(crate) fn account(&self, registrant: &str) -> u64 {
        self.0.hash_one(registrant)
    }

    fn fixed(&self, p: &PeerInfo) -> u64 {
        // Named, so that a field added to either type is not forgotten here.
        let PeerInfo {
            node_key: _,
            disco_key,
            quic_pin,
            kind,
            machine_id,
            name,
            endpoints: _,
            online: _,
            version,
            grant,
        } = p;
        let mut h = self.0.build_hasher();
        disco_key.hash(&mut h);
        quic_pin.hash(&mut h);
        matches!(kind, NodeKind::Machine).hash(&mut h);
        machine_id.hash(&mut h);
        name.hash(&mut h);
        version.hash(&mut h);
        grant.is_some().hash(&mut h);
        if let Some(cua_mesh::proto::Grant {
            user,
            account,
            email,
            name,
            role,
            device,
        }) = grant
        {
            (user, account, email, name, role, device).hash(&mut h);
        }
        h.finish()
    }
}

impl Map {
    /// What is new since `sent`, the last map the node got.
    fn change_since(&self, sent: Option<&Self>) -> Option<Change> {
        let mut change = Change {
            first: sent.is_none(),
            peers: sent.is_none(),
            lanes: BTreeSet::new(),
            taken: BTreeSet::new(),
        };
        let Some(sent) = sent else {
            // Whoever connects is sent a map, whatever its peers do.
            change.lanes.insert(self.own);
            return Some(change);
        };
        for (key, now) in &self.peers {
            let before = sent.peers.get(key);
            if before == Some(now) {
                continue;
            }
            change.lanes.insert(now.lane);
            change.peers |= before.is_none_or(|b| (b.fixed, b.lane) != (now.fixed, now.lane));
            if before.is_some_and(|b| now.rank < b.rank) {
                change.taken.insert(now.lane);
            }
        }
        for (key, before) in &sent.peers {
            if !self.peers.contains_key(key) {
                change.peers = true;
                change.lanes.insert(before.lane);
                change.taken.insert(before.lane);
            }
        }
        (!change.lanes.is_empty()).then_some(change)
    }

    /// Whether the map names `peer`.
    pub(crate) fn has(&self, peer: &PublicKey) -> bool {
        self.peers.contains_key(peer)
    }

    /// How many peers it names.
    pub(crate) fn len(&self) -> usize {
        self.peers.len()
    }

    /// The same node's map without any peer.
    pub(crate) fn emptied(self) -> Self {
        Self {
            peers: HashMap::new(),
            ..self
        }
    }
}

/// The budget's reserve, when relayed traffic has stopped.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Reserve {
    /// The month.
    pub(crate) period: u32,
    /// All of it.
    pub(crate) bytes: u64,
    /// Whether accounts share it. Those of a static relay all are its
    /// operator's.
    pub(crate) shared: bool,
}

/// What is done about a node's map.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// It says what the node was told last.
    Same,
    /// It waits.
    Later,
    /// It is sent.
    Send(Granted),
}

/// A map that may be sent. [`Ledger::charge`] it once it was.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Granted {
    /// The map as sent: without the peers of lanes that used up too much.
    pub(crate) map: Map,
    /// It may take access away, so it may use all of the reserve.
    pub(crate) urgent: bool,
    lanes: BTreeSet<Lane>,
}

/// What a lane, or all of an account's lanes with others, used.
#[derive(Debug)]
struct Used {
    /// Below zero: a debt.
    tokens: f64,
    at: Instant,
    /// Bytes of this month's reserve.
    reserve: u64,
}

impl Used {
    fn new(scale: f64, now: Instant) -> Self {
        Self {
            tokens: MAP_BURST * scale,
            at: now,
            reserve: 0,
        }
    }

    fn refill(&mut self, scale: f64, now: Instant) {
        let gained = now.saturating_duration_since(self.at).as_secs_f64() * MAP_PER_SEC * scale;
        self.tokens = (self.tokens + gained).min(MAP_BURST * scale);
        self.at = now;
    }

    fn has_room(&self, share: Option<u64>) -> bool {
        self.tokens > 0.0 && share.is_none_or(|share| self.reserve < share)
    }

    /// It used as much again as it may.
    fn is_spent(&self, share: Option<u64>) -> bool {
        self.tokens <= -MAP_BURST
            || share.is_some_and(|share| self.reserve >= share.saturating_mul(2))
    }
}

/// What each account used lately. See the module docs.
#[derive(Debug, Default)]
pub(crate) struct Ledger {
    lanes: HashMap<Lane, Used>,
    /// By owner: its lanes with others.
    partners: HashMap<u64, Used>,
    /// By account: the discovery packets it sent out of the reserve.
    discovery: HashMap<u64, u64>,
    /// The month the shares of the reserve are of.
    period: u32,
}

impl Ledger {
    /// What to do about `map`, when the node's last one was `sent`. `reserve`
    /// once relayed traffic stopped.
    pub(crate) fn judge(
        &mut self,
        mut map: Map,
        sent: Option<&Map>,
        reserve: Option<Reserve>,
        now: Instant,
    ) -> Verdict {
        let Some(change) = map.change_since(sent) else {
            return Verdict::Same;
        };
        let share = self.share(reserve, MAP_SHARE);
        let urgent = change.first || !change.taken.is_empty();
        let lanes = if change.first {
            change.lanes
        } else if urgent {
            change.taken
        } else if reserve.is_some() && !change.peers {
            return Verdict::Later;
        } else {
            let mut open = change.lanes;
            open.retain(|lane| self.has_room(*lane, share, now));
            open
        };
        if lanes.is_empty() {
            return Verdict::Later;
        }
        // A spent lane adds nothing to a map that is sent for another one,
        // and is left out of one that is sent for it.
        let all: BTreeSet<Lane> = map.peers.values().map(|p| p.lane).collect();
        let spent = |lane: &Lane| self.lane(*lane, now).is_spent(share);
        let spent: BTreeSet<Lane> = all.union(&lanes).copied().filter(spent).collect();
        if change.first && spent.contains(&map.own) {
            map.peers.clear();
        }
        map.peers.retain(|key, p| {
            !spent.contains(&p.lane)
                || (!lanes.contains(&p.lane) && sent.is_some_and(|s| s.has(key)))
        });
        if sent == Some(&map) {
            return Verdict::Later;
        }
        Verdict::Send(Granted { map, urgent, lanes })
    }

    /// `granted` was sent, for `bytes` of the budget.
    pub(crate) fn charge(
        &mut self,
        granted: &Granted,
        bytes: u64,
        reserve: Option<Reserve>,
        now: Instant,
    ) {
        for lane in &granted.lanes {
            let partners = (lane.owner != lane.other && !granted.urgent)
                .then(|| partners(&mut self.partners, lane.owner, now));
            let lane = lane_of(&mut self.lanes, *lane, now);
            for used in std::iter::once(lane).chain(partners) {
                used.tokens -= bytes as f64;
                if reserve.is_some() {
                    used.reserve = used.reserve.saturating_add(bytes);
                }
            }
        }
        if self.lanes.len() > MAX_LANES {
            self.forget_idle(now);
        }
    }

    /// Whether `account` may send another discovery packet of `bytes` out of
    /// the reserve, which is then charged to it.
    pub(crate) fn discover(&mut self, account: u64, bytes: u64, reserve: Reserve) -> bool {
        let share = self.share(Some(reserve), DISCOVERY_SHARE);
        let used = self.discovery.entry(account).or_default();
        let after = used.saturating_add(bytes);
        let fits = share.is_none_or(|share| after <= share);
        if fits {
            *used = after;
        }
        fits
    }

    /// One part in `parts` of `reserve`, where it is shared. A new month
    /// starts new shares.
    fn share(&mut self, reserve: Option<Reserve>, parts: u64) -> Option<u64> {
        let reserve = reserve?;
        if self.period != reserve.period {
            self.period = reserve.period;
            self.discovery.clear();
            for used in self.lanes.values_mut().chain(self.partners.values_mut()) {
                used.reserve = 0;
            }
        }
        reserve.shared.then_some(reserve.bytes / parts)
    }

    fn lane(&mut self, lane: Lane, now: Instant) -> &Used {
        lane_of(&mut self.lanes, lane, now)
    }

    fn has_room(&mut self, lane: Lane, share: Option<u64>, now: Instant) -> bool {
        let together = share.map(|share| share.saturating_mul(PARTNERS as u64));
        self.lane(lane, now).has_room(share)
            && (lane.owner == lane.other
                || partners(&mut self.partners, lane.owner, now).has_room(together))
    }

    fn forget_idle(&mut self, now: Instant) {
        let busy = |used: &mut Used, scale: f64| {
            used.refill(scale, now);
            used.reserve > 0 || used.tokens < MAP_BURST * scale
        };
        self.lanes.retain(|_, used| busy(used, 1.0));
        self.partners.retain(|_, used| busy(used, PARTNERS));
    }
}

fn lane_of(lanes: &mut HashMap<Lane, Used>, lane: Lane, now: Instant) -> &mut Used {
    let used = lanes.entry(lane).or_insert_with(|| Used::new(1.0, now));
    used.refill(1.0, now);
    used
}

fn partners(all: &mut HashMap<u64, Used>, owner: u64, now: Instant) -> &mut Used {
    let used = all.entry(owner).or_insert_with(|| Used::new(PARTNERS, now));
    used.refill(PARTNERS, now);
    used
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cua_mesh::proto::Grant;
    use cua_mesh::SecretKey;

    use super::*;

    const ADA: u64 = 1;
    const BOB: u64 = 2;
    const MIB: u64 = 1 << 20;

    fn peer(role: &str) -> PeerInfo {
        PeerInfo {
            node_key: SecretKey::generate().public(),
            disco_key: SecretKey::generate().public(),
            quic_pin: "0".repeat(64),
            kind: NodeKind::Client,
            machine_id: None,
            name: "n".into(),
            endpoints: Vec::new(),
            online: true,
            version: 1,
            grant: Some(Grant {
                role: role.into(),
                ..Grant::default()
            }),
        }
    }

    /// Ada's machine, and what it was told.
    struct Machine {
        hashes: Hashes,
        ledger: Ledger,
        now: Instant,
        reserve: Option<Reserve>,
        sent: Option<Map>,
        /// Each peer and its account.
        peers: Vec<(PeerInfo, u64)>,
    }

    impl Machine {
        fn new() -> Self {
            Self {
                hashes: Hashes::default(),
                ledger: Ledger::default(),
                now: Instant::now(),
                reserve: None,
                sent: None,
                peers: vec![
                    (peer("owner"), ADA),
                    (peer("shared"), BOB),
                    (peer("shared"), BOB),
                ],
            }
        }

        /// The peers in the map it gets now, which costs `bytes`; `None`: it
        /// gets none.
        fn told(&mut self, bytes: u64) -> Option<usize> {
            let peers: Vec<_> = self.peers.iter().map(|(p, _)| p.clone()).collect();
            let of = |key: &PublicKey| {
                let found = self.peers.iter().find(|(p, _)| p.node_key == *key);
                found.map(|(_, account)| *account)
            };
            let map = self.hashes.map(NodeKind::Machine, Some(ADA), &peers, of);
            let sent = self.sent.as_ref();
            match self.ledger.judge(map, sent, self.reserve, self.now) {
                Verdict::Send(granted) => {
                    self.ledger.charge(&granted, bytes, self.reserve, self.now);
                    let named = granted.map.len();
                    self.sent = Some(granted.map);
                    Some(named)
                }
                _ => None,
            }
        }

        fn moves(&mut self, peer: usize) {
            let p = &mut self.peers[peer].0;
            p.online = !p.online;
        }
    }

    #[test]
    fn only_a_map_that_says_something_new_is_sent() {
        let mut m = Machine::new();
        assert_eq!(m.told(1), Some(3));
        assert_eq!(m.told(1), None);
        let changes: [fn(&mut PeerInfo); 9] = [
            |p| p.disco_key = SecretKey::generate().public(),
            |p| p.quic_pin = "1".repeat(64),
            |p| p.name = "other".into(),
            |p| p.machine_id = Some("m".into()),
            |p| p.version = 2,
            |p| p.online = false,
            |p| p.endpoints = vec!["203.0.113.9:1".parse().unwrap()],
            |p| p.grant.as_mut().unwrap().email = Some("a@example.test".into()),
            |p| p.grant = None,
        ];
        for (i, change) in changes.into_iter().enumerate() {
            change(&mut m.peers[0].0);
            assert_eq!(m.told(1), Some(3), "change {i}");
            assert_eq!(m.told(1), None, "change {i}");
        }
    }

    /// Bob's nodes change without end: what the machine hears about Ada's own
    /// does not wait for it.
    #[test]
    fn a_partner_that_keeps_changing_holds_up_only_itself() {
        let mut m = Machine::new();
        m.told(MIB);
        let mut sent = 0;
        loop {
            m.moves(1);
            if m.told(MIB).is_none() {
                break;
            }
            sent += 1;
            assert!(sent < 100, "no pace");
        }
        assert_eq!(sent, MAP_BURST as u64 / MIB);
        m.moves(0);
        assert_eq!(m.told(MIB), Some(3));
        // That map said the latest of Bob's too. The next waits its turn.
        m.moves(1);
        assert_eq!(m.told(MIB), None);
        m.now += Duration::from_secs(60);
        assert_eq!(m.told(MIB), Some(3));
    }

    #[test]
    fn taking_access_away_never_waits_and_cannot_be_repeated_for_ever() {
        let mut m = Machine::new();
        m.told(1);
        while {
            m.moves(1);
            m.told(MIB).is_some()
        } {}
        // A lower role, then a peer that is gone.
        m.peers[2].0.grant.as_mut().unwrap().role = "viewer".into();
        assert_eq!(m.told(MIB), Some(3));
        m.peers[2].0.grant.as_mut().unwrap().role = "owner".into();
        assert_eq!(m.told(MIB), None, "more access waits");
        let gone = m.peers.pop().unwrap();
        assert_eq!(m.told(MAP_BURST as u64), Some(2));
        m.peers.push(gone);
        assert_eq!(m.told(MIB), None, "a new peer waits");
        // So much was sent for Bob that the machine hears of none of his nodes
        // now: one more that is gone takes them all.
        let mut others = Machine::new();
        others.peers.extend([(peer("shared"), BOB)]);
        others.told(1);
        others.peers.pop();
        assert_eq!(others.told(3 * MAP_BURST as u64), Some(3));
        others.peers.pop();
        assert_eq!(others.told(MIB), Some(1));
        others.moves(0);
        assert_eq!(others.told(MIB), Some(1), "and nobody brings him back");
        others.now += Duration::from_secs(2 * 3600);
        assert_eq!(others.told(MIB), Some(2));
    }

    #[test]
    fn a_connection_that_keeps_coming_back_gets_maps_that_cost_nothing() {
        let mut m = Machine::new();
        let mut full = 0;
        for _ in 0..1000 {
            m.sent = None;
            match m.told(MIB) {
                Some(0) => {}
                Some(_) => full += 1,
                None => panic!("a first map may take access away"),
            }
        }
        assert_eq!(full, 2 * MAP_BURST as u64 / MIB);
    }

    #[test]
    fn at_the_limit_a_lane_has_its_share_and_peers_that_only_moved_wait() {
        let mut m = Machine::new();
        m.told(1);
        let reserve = |period| Reserve {
            period,
            bytes: 200 * MIB,
            shared: true,
        };
        m.reserve = Some(reserve(202701));
        m.moves(0);
        assert_eq!(m.told(1), None);
        // A new one is told, and the moves with it, until Ada's share is used.
        m.peers.push((peer("owner"), ADA));
        assert_eq!(m.told(MIB), Some(4));
        m.peers.push((peer("owner"), ADA));
        assert_eq!(m.told(MIB), None);
        // Bob has his own.
        m.peers.push((peer("shared"), BOB));
        assert_eq!(m.told(MIB), Some(6));
        m.peers.push((peer("owner"), ADA));
        assert_eq!(m.told(MIB), None);
        // The next month has new ones.
        m.reserve = Some(reserve(202702));
        assert_eq!(m.told(MIB), Some(7));
        // On a static relay there is nobody to share with.
        m.reserve = Some(Reserve {
            shared: false,
            ..reserve(202702)
        });
        for n in 8..20 {
            m.peers.push((peer("owner"), ADA));
            assert_eq!(m.told(MIB), Some(n));
        }
    }

    #[test]
    fn discovery_at_the_limit_is_shared_out_too() {
        let mut l = Ledger::default();
        let reserve = Reserve {
            period: 202701,
            bytes: 20_000,
            shared: true,
        };
        assert!(l.discover(ADA, 1000, reserve));
        assert!(!l.discover(ADA, 1, reserve));
        assert!(l.discover(BOB, 1000, reserve));
        let next = Reserve {
            period: 202702,
            ..reserve
        };
        assert!(l.discover(ADA, 1000, next));
    }

    #[test]
    fn idle_lanes_are_forgotten_and_busy_ones_are_not() {
        let mut m = Machine::new();
        m.told(1);
        for other in 10..10 + 2 * MAX_LANES as u64 {
            m.peers[1].1 = other;
            m.told(1);
            m.now += Duration::from_secs(1);
        }
        assert!(m.ledger.lanes.len() <= MAX_LANES + 1);
        assert!(!m.ledger.lanes.is_empty());
    }
}
