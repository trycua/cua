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
//! - **Lanes.** What a map costs is charged to the [`Lane`] of what changed:
//!   the node's account and the peer's. Each lane has its own pace
//!   ([`MAP_BURST`], [`MAP_PER_SEC`]), and so have all lanes of one account
//!   with others together ([`Purse::Others`]). So an account that keeps
//!   changing, or keeps changing who may reach it, delays what others hear
//!   about it, and never what they hear about themselves or anyone else.
//! - **What waits.** Past its pace, a lane's new peers, endpoints and names
//!   wait, and go out together in one map. A map that takes access away does
//!   not wait, nor does the first one of a connection, which may: a machine
//!   must not go on serving a peer it lost. They are charged like any other,
//!   so what waits then waits longer. Who used up as much again that way is
//!   left out of such maps until its turn comes: the same peers are gone with
//!   less to send.
//! - **At the monthly limit** maps live on the budget's reserve. Peers that
//!   know each other exchange endpoints in discovery packets, so a map goes
//!   out only for peers that are new, changed or gone, and each [`Purse`] has
//!   a share of the reserve ([`MAP_SHARE`]) for the rest of the month.
//! - **A map that names nobody** is as small as the welcome before it, and is
//!   not charged. So access can be taken away even when nothing else can be
//!   sent.
//!
//! The shares are kept in memory: a relay that restarts hands them out again.

use std::collections::{BTreeSet, HashMap};
use std::hash::{BuildHasher, Hash as _, Hasher as _, RandomState};
use std::time::{Duration, Instant};

use cua_mesh::proto::{NodeKind, PeerInfo};
use cua_mesh::PublicKey;

/// Map bytes a lane may send at once. All maps of a full account, each node
/// with many endpoints, are about 20 MiB.
const MAP_BURST: f64 = (64 << 20) as f64;
/// Map bytes a second a lane gets back.
const MAP_PER_SEC: f64 = (32 << 10) as f64;
/// A lane's share of the reserve: one part in this many.
const MAP_SHARE: u64 = 200;
/// Purses remembered before the idle ones are forgotten.
const MAX_PURSES: usize = 4096;
/// No month is longer: what was used of its reserve is history.
const MONTH: Duration = Duration::from_secs(31 * 86_400);

/// Whose change a map is sent for: the (hashed) accounts or static tokens of
/// a node and its peer, in order. Twice the same one: its own nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct Lane(u64, u64);

impl Lane {
    fn new(a: u64, b: u64) -> Self {
        Self(a.min(b), a.max(b))
    }

    /// Who pays for it.
    fn purses(self) -> impl Iterator<Item = Purse> {
        let others = |account| (self.0 != self.1).then_some(Purse::Others(account));
        [Some(Purse::Lane(self)), others(self.0), others(self.1)]
            .into_iter()
            .flatten()
    }
}

/// What has a pace and a share of the reserve of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Purse {
    Lane(Lane),
    /// All lanes of an account with others.
    Others(u64),
    /// The discovery packets an account sends out of the reserve.
    Discovery(u64),
}

impl Purse {
    /// What it may use, in lanes' worth.
    fn worth(self) -> u32 {
        match self {
            Self::Lane(_) => 1,
            Self::Others(_) => 8,
            Self::Discovery(_) => 10,
        }
    }

    fn burst(self) -> f64 {
        MAP_BURST * f64::from(self.worth())
    }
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
pub(crate) struct Change {
    /// It may take access away: a peer is gone or may do less, or the
    /// connection has had no map.
    urgent: bool,
    /// More than endpoints and who is online.
    peers: bool,
    /// The lanes of what changed; of an urgent change, only of what was taken.
    lanes: BTreeSet<Lane>,
}

/// Hashes what maps are compared by. Seeded, so nobody can look for a change
/// that goes unnoticed.
#[derive(Debug, Default)]
pub(crate) struct Hashes(RandomState);

impl Hashes {
    /// The map `peers` of a node of the account `me`, whose peers' own accounts
    /// `of` names. A static relay's client has none (`None`): it goes with the
    /// machine it is paired with.
    pub(crate) fn map(
        &self,
        me: Option<u64>,
        peers: &[PeerInfo],
        of: impl Fn(&PublicKey) -> Option<u64>,
    ) -> Map {
        let told = |p: &PeerInfo| {
            let theirs = of(&p.node_key);
            let mine = me.or(theirs).unwrap_or_default();
            Told {
                lane: Lane::new(mine, theirs.unwrap_or(mine)),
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
        let own = me.unwrap_or_default();
        Map {
            own: Lane::new(own, own),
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
    pub(crate) fn change_since(&self, sent: Option<&Self>) -> Option<Change> {
        let Some(sent) = sent else {
            // Whoever connects is sent a map, whatever its peers do.
            return Some(Change {
                urgent: true,
                peers: true,
                lanes: BTreeSet::from([self.own]),
            });
        };
        let mut peers = false;
        let (mut changed, mut taken) = (BTreeSet::new(), BTreeSet::new());
        for (key, now) in &self.peers {
            let before = sent.peers.get(key);
            if before == Some(now) {
                continue;
            }
            changed.insert(now.lane);
            peers |= before.is_none_or(|b| (b.fixed, b.lane) != (now.fixed, now.lane));
            if before.is_some_and(|b| now.rank < b.rank) {
                taken.insert(now.lane);
            }
        }
        for (key, before) in &sent.peers {
            if !self.peers.contains_key(key) {
                peers = true;
                taken.insert(before.lane);
            }
        }
        let urgent = !taken.is_empty();
        let lanes = if urgent { taken } else { changed };
        (!lanes.is_empty()).then_some(Change {
            urgent,
            peers,
            lanes,
        })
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

impl Reserve {
    /// What of it `purse` may use; `None`: all.
    fn share(self, purse: Purse) -> Option<u64> {
        let share = (self.bytes / MAP_SHARE).saturating_mul(purse.worth().into());
        self.shared.then_some(share.max(1))
    }
}

/// A map that may be sent. [`Ledger::charge`] it once it was.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Granted {
    /// The map as sent: without the peers of those who used up too much.
    pub(crate) map: Map,
    /// It may take access away, so it may use all of the reserve.
    pub(crate) urgent: bool,
    payers: BTreeSet<Purse>,
}

/// What a [`Purse`] used.
#[derive(Debug)]
struct Used {
    /// Map bytes it had left at `at`. Below zero: a debt.
    tokens: f64,
    /// When it last paid.
    at: Instant,
    /// Bytes used of the reserve, and of which month's.
    reserve: u64,
    period: u32,
}

impl Used {
    fn tokens(&self, purse: Purse, now: Instant) -> f64 {
        let since = now.saturating_duration_since(self.at).as_secs_f64();
        let gained = since * MAP_PER_SEC * f64::from(purse.worth());
        (self.tokens + gained).min(purse.burst())
    }

    /// Whether forgetting it would change anything.
    fn is_busy(&self, purse: Purse, now: Instant) -> bool {
        self.tokens(purse, now) < purse.burst()
            || (self.reserve > 0 && now.saturating_duration_since(self.at) < MONTH)
    }
}

/// What each account used lately. See the module docs.
#[derive(Debug, Default)]
pub(crate) struct Ledger {
    /// Who never paid, or not lately, is not in it.
    used: HashMap<Purse, Used>,
    /// How many make the idle ones be looked for, when over [`MAX_PURSES`].
    forget_at: usize,
}

impl Ledger {
    /// What to send of `map`, which is `change` away from `sent`, the node's
    /// last one. `None`: it waits. `reserve` once relayed traffic stopped.
    pub(crate) fn judge(
        &self,
        mut map: Map,
        mut change: Change,
        sent: Option<&Map>,
        reserve: Option<Reserve>,
        now: Instant,
    ) -> Option<Granted> {
        if !change.urgent {
            if reserve.is_some() && !change.peers {
                return None;
            }
            change
                .lanes
                .retain(|lane| lane.purses().all(|p| self.left(p, reserve, now) > 0.0));
            if change.lanes.is_empty() {
                return None;
            }
        }
        // Who owes as much as it may use at once adds nothing to a map that is
        // sent for another, and is left out of one that is sent for it.
        let spent = |purse: &Purse| self.left(*purse, reserve, now) <= -1.0;
        let payers: BTreeSet<Purse> = change.lanes.iter().flat_map(|l| l.purses()).collect();
        let out: BTreeSet<Purse> = payers.iter().copied().filter(spent).collect();
        if sent.is_none() && !out.is_empty() {
            map.peers.clear();
        }
        map.peers.retain(|key, p| {
            !p.lane.purses().any(|purse| out.contains(&purse))
                && (sent.is_some_and(|s| s.has(key)) || !p.lane.purses().any(|p| spent(&p)))
        });
        (sent != Some(&map)).then_some(Granted {
            map,
            urgent: change.urgent,
            payers,
        })
    }

    /// `granted` was sent, for `bytes` of the budget.
    pub(crate) fn charge(
        &mut self,
        granted: &Granted,
        bytes: u64,
        reserve: Option<Reserve>,
        now: Instant,
    ) {
        for purse in &granted.payers {
            self.pay(*purse, bytes, reserve, now);
        }
    }

    /// Whether `account` may send another discovery packet out of `reserve`.
    /// [`Ledger::discovered`] once it did: those it sends at the same time may
    /// take it past its share by one packet each.
    pub(crate) fn may_discover(&self, account: u64, reserve: Reserve, now: Instant) -> bool {
        self.left(Purse::Discovery(account), Some(reserve), now) > 0.0
    }

    /// `account` sent a discovery packet, for `bytes` of `reserve`.
    pub(crate) fn discovered(&mut self, account: u64, bytes: u64, reserve: Reserve, now: Instant) {
        self.pay(Purse::Discovery(account), bytes, Some(reserve), now);
    }

    /// The part `purse` has left of what it may use at once, or of its share
    /// of `reserve` if that is less. Below zero: what it owes.
    fn left(&self, purse: Purse, reserve: Option<Reserve>, now: Instant) -> f64 {
        let Some(used) = self.used.get(&purse) else {
            return 1.0;
        };
        let pace = used.tokens(purse, now) / purse.burst();
        let share = reserve
            .filter(|r| r.period == used.period)
            .and_then(|r| r.share(purse))
            .map_or(1.0, |share| 1.0 - used.reserve as f64 / share as f64);
        pace.min(share)
    }

    fn pay(&mut self, purse: Purse, bytes: u64, reserve: Option<Reserve>, now: Instant) {
        let used = self.used.entry(purse).or_insert_with(|| Used {
            tokens: purse.burst(),
            at: now,
            reserve: 0,
            period: 0,
        });
        used.tokens = used.tokens(purse, now) - bytes as f64;
        used.at = now;
        if let Some(Reserve { period, .. }) = reserve {
            if used.period != period {
                (used.period, used.reserve) = (period, 0);
            }
            used.reserve = used.reserve.saturating_add(bytes);
        }
        if self.used.len() > self.forget_at.max(MAX_PURSES) {
            self.used.retain(|purse, used| used.is_busy(*purse, now));
            // Not again for every map while they are all busy.
            self.forget_at = self.used.len() * 2;
        }
    }
}

#[cfg(test)]
mod tests {
    use cua_mesh::proto::Grant;
    use cua_mesh::SecretKey;

    use super::*;

    const ADA: u64 = 1;
    const BOB: u64 = 2;
    const MIB: u64 = 1 << 20;
    const RESERVE: Reserve = Reserve {
        period: 202701,
        bytes: 200 * MIB,
        shared: true,
    };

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
            let map = self.hashes.map(Some(ADA), &peers, of);
            let sent = self.sent.as_ref();
            let change = map.change_since(sent)?;
            let granted = self
                .ledger
                .judge(map, change, sent, self.reserve, self.now)?;
            let named = granted.map.len();
            // One that names nobody is free.
            if named > 0 {
                self.ledger.charge(&granted, bytes, self.reserve, self.now);
            }
            self.sent = Some(granted.map);
            Some(named)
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
        let reserve = |period| Reserve { period, ..RESERVE };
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

    /// Ada lets one account after another reach her machine, and takes it back.
    #[test]
    fn rotating_who_may_reach_a_machine_uses_no_more_than_one_accounts_share() {
        for reserve in [None, Some(RESERVE)] {
            let mut m = Machine::new();
            m.reserve = reserve;
            let share = reserve.map_or(MAP_BURST as u64, |r| r.bytes / MAP_SHARE);
            m.told(1);
            let mut sent = 0;
            for other in 100..1100 {
                m.peers[1] = (peer("shared"), other);
                if m.told(share / 10).is_some_and(|named| named > 0) {
                    sent += share / 10;
                }
            }
            assert!(sent > 2 * share, "{sent}");
            assert!(sent < 20 * share, "{} shares", sent / share);
            // Nor did Bob's go with it, or what Ada hears of her own.
            let bobs = Lane::new(BOB, 100);
            let now = m.now;
            assert!(bobs.purses().all(|p| m.ledger.left(p, reserve, now) > 0.0));
            m.peers.push((peer("owner"), ADA));
            assert_eq!(m.told(1), Some(2));
            // All of hers with others are left out, and none comes back.
            m.peers[1] = (peer("shared"), 2000);
            assert_eq!(m.told(1), None);
        }
    }

    /// Ada's nodes come and go at the machines of everyone who shares with her.
    #[test]
    fn an_account_many_share_with_uses_no_more_than_its_share_either() {
        let (hashes, mut ledger, now) = (Hashes::default(), Ledger::default(), Instant::now());
        let share = RESERVE.bytes / MAP_SHARE;
        let mut sent = 0;
        for owner in 100..1100 {
            let before = hashes.map(Some(owner), &[], |_| None);
            let map = hashes.map(Some(owner), &[peer("shared")], |_| Some(ADA));
            let change = map.change_since(Some(&before)).unwrap();
            let granted = ledger.judge(map, change, Some(&before), Some(RESERVE), now);
            if let Some(granted) = granted {
                ledger.charge(&granted, share / 2, Some(RESERVE), now);
                sent += share / 2;
            }
        }
        assert_eq!(sent, 8 * share);
    }

    #[test]
    fn discovery_at_the_limit_is_shared_out_too() {
        let mut l = Ledger::default();
        let now = Instant::now();
        let share = RESERVE.bytes / 20;
        assert!(l.may_discover(ADA, RESERVE, now));
        l.discovered(ADA, share - 1, RESERVE, now);
        assert!(l.may_discover(ADA, RESERVE, now));
        l.discovered(ADA, 1, RESERVE, now);
        assert!(!l.may_discover(ADA, RESERVE, now));
        assert!(l.may_discover(BOB, RESERVE, now));
        let next = Reserve {
            period: 202702,
            ..RESERVE
        };
        assert!(l.may_discover(ADA, next, now));
    }

    #[test]
    fn only_who_paid_lately_is_remembered() {
        let mut m = Machine::new();
        m.told(1);
        let first = m.ledger.used.len();
        // Judged, and not sent.
        for other in 100..200 {
            let map = m.hashes.map(Some(other), &[peer("shared")], |_| Some(BOB));
            let change = map.change_since(None).unwrap();
            assert!(m.ledger.judge(map, change, None, None, m.now).is_some());
            assert!(m.ledger.may_discover(other, RESERVE, m.now));
        }
        assert_eq!(m.ledger.used.len(), first);

        let pay = |m: &mut Machine, accounts: std::ops::Range<u64>| {
            for account in accounts {
                m.ledger.discovered(account, 1, RESERVE, m.now);
                m.now += Duration::from_millis(1);
            }
        };
        let many = MAX_PURSES as u64;
        // All of them used this month's reserve, which is not forgotten ...
        pay(&mut m, 0..2 * many);
        assert!(m.ledger.used.len() >= 2 * MAX_PURSES);
        // ... before the month is over.
        m.now += MONTH;
        pay(&mut m, 2 * many..5 * many);
        assert!(m.ledger.used.len() <= 3 * MAX_PURSES + 1);
        assert!(!m.ledger.used.contains_key(&Purse::Discovery(0)));
    }
}
