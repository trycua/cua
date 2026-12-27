// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The owner side of replication: ship the log to every machine that holds
//! a copy, resuming from what each has applied.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::node::{Inner, State, save_eras};
use super::oplog::Op;
use super::roles::Role;
use super::wire::{Msg, RecordW};
use crate::backend::Backend;

pub(super) type Shipping = std::sync::Mutex<HashMap<String, Arc<AtomicBool>>>;

/// Whether this machine and `peer` are still in `lineage`.
fn same_lineage(st: &State, peer: &str, lineage: &str) -> bool {
    st.eras.lineage == lineage
        && !st
            .peers
            .get(peer)
            .is_some_and(|p| p.other_lineage(&st.eras.lineage))
}

impl Inner {
    pub(super) async fn ship_all_loop(self: Arc<Self>) {
        loop {
            tokio::select! {
                _ = self.wake.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
            if self.closed.load(Ordering::SeqCst) {
                return;
            }
            self.wait_unfrozen().await;
            if self.self_away.load(Ordering::SeqCst) {
                continue;
            }
            let targets: Vec<String> = {
                let st = self.st.lock().await;
                if st.eras.owner() != self.me {
                    continue;
                }
                let layout = self.layout_locked(&st);
                layout
                    .replicas
                    .iter()
                    .filter(|r| **r != self.me && layout.role_of(r) == Role::Replica)
                    .filter(|r| {
                        !st.peers
                            .get(*r)
                            .is_some_and(|p| p.other_lineage(&st.eras.lineage))
                    })
                    .cloned()
                    .collect()
            };
            for peer in targets {
                if self.ctl_link(&peer).is_none() {
                    continue;
                }
                let flag = {
                    let mut m = self.shipping.lock().expect("shipping");
                    m.entry(peer.clone()).or_default().clone()
                };
                if flag.swap(true, Ordering::SeqCst) {
                    continue;
                }
                let me = self.clone();
                tokio::spawn(async move {
                    me.ship_until_idle(&peer).await;
                    flag.store(false, Ordering::SeqCst);
                });
            }
        }
    }

    async fn ship_until_idle(self: &Arc<Self>, peer: &str) {
        let mut last_acked = None;
        loop {
            if self.closed.load(Ordering::SeqCst) {
                return;
            }
            let Some(link) = self.ctl_link(peer) else {
                return;
            };
            let (epoch, lineage, acked, recs, tail) = {
                let st = self.st.lock().await;
                if st.eras.owner() != self.me {
                    return;
                }
                let p = st.peers.get(peer);
                if p.is_some_and(|p| p.other_lineage(&st.eras.lineage)) {
                    // It would take this volume's files for its own.
                    return;
                }
                let acked = p.map_or(super::era::Pos::ZERO, |p| p.acked);
                (
                    st.eras.epoch(),
                    st.eras.lineage.clone(),
                    acked,
                    st.log.after(acked, self.cfg.batch),
                    st.log.tail(),
                )
            };
            if last_acked == Some(acked) {
                // No progress since the last round: wait for news.
                return;
            }
            let Some(recs) = recs else {
                // The log no longer reaches this replica: it pulls a snapshot.
                let r = link
                    .call(Msg::Snapshot { at: tail }, &[], self.cfg.data_timeout * 30)
                    .await;
                match r {
                    Ok((Msg::Ack { applied }, _)) => {
                        if !self.set_acked(peer, applied, &lineage).await {
                            return;
                        }
                    }
                    Ok((Msg::Error { message, .. }, _)) => {
                        tracing::warn!(peer, %message, "replica: a snapshot could not be applied");
                        return;
                    }
                    _ => return,
                }
                last_acked = Some(acked);
                continue;
            };
            if recs.is_empty() {
                return;
            }
            let mut data: Vec<u8> = vec![];
            let mut out = Vec::with_capacity(recs.len());
            for r in recs {
                let mut body = None;
                if let Op::Put { meta, .. } = &r.op
                    && meta.size <= self.cfg.inline_max as u64
                    && data.len() + (meta.size as usize) < (1 << 20)
                    && let Ok((bytes, _)) = self.store.get(&meta.key, Some(&meta.version)).await
                {
                    body = Some((data.len() as u64, bytes.len() as u64));
                    data.extend_from_slice(&bytes);
                }
                out.push(RecordW {
                    pos: r.pos,
                    op: r.op,
                    at_ms: r.at_ms,
                    body,
                });
            }
            let t0 = std::time::Instant::now();
            let n_out = out.len();
            let reply = link
                .call(
                    Msg::Append {
                        epoch,
                        records: out,
                    },
                    &data,
                    self.cfg.call_timeout * 10,
                )
                .await;
            tracing::debug!(peer, n = n_out, took = ?t0.elapsed(), ok = reply.is_ok(), "replica: append sent");
            last_acked = Some(acked);
            match reply {
                Ok((Msg::Ack { applied }, _)) => {
                    if !self.set_acked(peer, applied, &lineage).await {
                        return;
                    }
                    if applied > acked {
                        last_acked = None;
                    }
                }
                Ok((Msg::Behind { applied }, _)) => {
                    {
                        let mut st = self.st.lock().await;
                        if !same_lineage(&st, peer, &lineage) {
                            return;
                        }
                        if let Some(p) = st.peers.get_mut(peer) {
                            p.acked = applied;
                        }
                    }
                    if applied != acked {
                        last_acked = None;
                    }
                }
                Ok((Msg::Fenced { eras }, _)) => {
                    let advanced = {
                        let mut st = self.st.lock().await;
                        // Either machine may have changed volume meanwhile.
                        if !same_lineage(&st, peer, &lineage) {
                            return;
                        }
                        let a = st.eras.adopt_from(&eras);
                        if a {
                            let _ = save_eras(&self.dir, &st.eras);
                        }
                        a
                    };
                    if advanced {
                        self.reconcile_eras().await;
                    }
                    return;
                }
                Ok((Msg::Error { kind, message }, _)) => {
                    let _ = kind;
                    {
                        let mut st = self.st.lock().await;
                        if let Some(p) = st.peers.get_mut(peer) {
                            p.problem = Some(message);
                        }
                    }
                    return;
                }
                _ => return,
            }
        }
    }

    async fn set_acked(&self, peer: &str, applied: super::era::Pos, lineage: &str) -> bool {
        {
            let mut st = self.st.lock().await;
            if !same_lineage(&st, peer, lineage) {
                return false;
            }
            let sample = st
                .written_at
                .get(&applied)
                .map(|t| t.elapsed().as_millis() as f64);
            if let Some(p) = st.peers.get_mut(peer) {
                // A repeated or late acknowledgement is no measure of how
                // fast the machine answers, nor a sign that it recovered.
                if p.answer(applied) {
                    if let Some(ms) = sample {
                        p.ack_rtt_ms = if p.ack_rtt_ms == 0.0 {
                            ms
                        } else {
                            0.7 * p.ack_rtt_ms + 0.3 * ms
                        };
                    }
                    p.problem = None;
                }
                if applied > p.acked {
                    p.acked = applied;
                }
                if applied > p.applied {
                    p.applied = applied;
                }
            }
        }
        self.acks
            .send_replace(self.seq_ack_counter.fetch_add(1, Ordering::Relaxed));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::super::era::{EraRec, Pos};
    use super::super::link::{Handler, Link, Stream};
    use super::super::node::{Config, ReplicaNode};
    use super::super::roles::{Facts, Member};
    use super::super::simnet::SimNet;
    use super::super::wire::{self, Beat, Chan, Frame, Hello};
    use super::*;
    use crate::fs::FsBackend;
    use std::time::Instant;
    use tokio::io::AsyncWriteExt as _;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    fn at(seq: u64) -> Pos {
        Pos { epoch: 1, seq }
    }

    /// The studio, which owns the volume and wants a second copy on the
    /// laptop. Neither runs its loops: the test plays the laptop's part.
    async fn studio(dir: &std::path::Path) -> ReplicaNode {
        studio_on(&SimNet::new(), dir).await
    }

    async fn studio_on(net: &SimNet, dir: &std::path::Path) -> ReplicaNode {
        let members = [("studio", 9000), ("laptop", 2000)]
            .map(|(id, rank)| Member {
                id: id.into(),
                name: id.into(),
                facts: Facts {
                    rank,
                    free_disk: 500 << 30,
                    ..Default::default()
                },
                last_seen_ms: 0,
            })
            .to_vec();
        let mut cfg = Config::fast();
        cfg.ack_wait = Duration::from_millis(20);
        let (transport, _) = net.join("studio");
        let node = ReplicaNode::open(
            cfg,
            "studio",
            "studio",
            dir,
            FsBackend::new(dir.join("data")),
            Arc::new(transport),
            members.clone(),
        )
        .await
        .unwrap();
        node.set_facts(members[0].facts.clone());
        let mut st = node.inner.st.lock().await;
        node.inner.peer_state(&mut st, "laptop");
        drop(st);
        node
    }

    async fn ack(node: &ReplicaNode, applied: Pos) -> bool {
        let lineage = node.inner.st.lock().await.eras.lineage.clone();
        node.inner.set_acked("laptop", applied, &lineage).await
    }

    async fn beat(node: &ReplicaNode, lineage: Option<&str>, applied: Pos) {
        let b = {
            let st = node.inner.st.lock().await;
            Beat {
                epoch: st.eras.epoch(),
                owner: st.eras.owner().to_string(),
                lineage: lineage.unwrap_or(&st.eras.lineage).to_string(),
                eras: vec![],
                problem: None,
                applied,
                tail: applied,
                facts: Facts::default(),
                pending: 0,
            }
        };
        node.inner.on_beat("laptop", b).await;
    }

    /// What the laptop says when its link comes up.
    async fn hello(node: &ReplicaNode, lineage: Option<&str>, applied: Pos) -> Hello {
        let st = node.inner.st.lock().await;
        Hello {
            machine: "laptop".into(),
            name: "laptop".into(),
            chan: Chan::Control,
            lineage: lineage.unwrap_or(&st.eras.lineage).to_string(),
            eras: st.eras.recs.clone(),
            applied,
            tail: applied,
            facts: Facts::default(),
            v: wire::VERSION,
        }
    }

    /// The laptop's `(acked, answered, missed_acks)`.
    async fn standing(node: &ReplicaNode) -> (Pos, Pos, u32) {
        let st = node.inner.st.lock().await;
        let p = &st.peers["laptop"];
        (p.acked, p.answered, p.missed_acks)
    }

    async fn missed(node: &ReplicaNode) -> u32 {
        node.inner.st.lock().await.peers["laptop"].missed_acks
    }

    /// Two writes wait for a laptop that has gone quiet after `at(5)`.
    async fn miss_two(node: &ReplicaNode) {
        assert!(ack(node, at(5)).await);
        assert_eq!(node.inner.wait_durable(at(5)).await, (2, true));
        assert_eq!(node.ack_waits(), 0);
        for seq in [6, 7] {
            assert_eq!(node.inner.wait_durable(at(seq)).await, (1, false));
        }
        assert_eq!((missed(node).await, node.ack_waits()), (2, 2));
    }

    #[tokio::test(start_paused = true)]
    async fn a_repeated_or_late_ack_does_not_make_writes_wait_again() {
        let dir = tempfile::tempdir().unwrap();
        let node = studio(dir.path()).await;
        miss_two(&node).await;
        for stale in [5, 4] {
            assert!(ack(&node, at(stale)).await);
            assert_eq!(missed(&node).await, 2, "ack of {stale}");
            assert_eq!(node.inner.wait_durable(at(8)).await, (1, false));
        }
        assert_eq!(node.ack_waits(), 2, "a stale ack brought the wait back");
        // News is an answer: the laptop is waited for again.
        assert!(ack(&node, at(6)).await);
        assert_eq!(missed(&node).await, 0);
        node.inner.wait_durable(at(8)).await;
        assert_eq!(node.ack_waits(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_heartbeat_handled_late_does_not_make_the_next_one_look_new() {
        let dir = tempfile::tempdir().unwrap();
        let node = studio(dir.path()).await;
        miss_two(&node).await;
        // The older beat moves `acked` back, and the same position again
        // (by beat or by ack) is still old news.
        beat(&node, None, at(4)).await;
        beat(&node, None, at(5)).await;
        assert_eq!(missed(&node).await, 2);
        beat(&node, None, at(4)).await;
        assert!(ack(&node, at(5)).await);
        assert_eq!(missed(&node).await, 2);
        beat(&node, None, at(6)).await;
        assert_eq!(missed(&node).await, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_position_in_another_volume_does_not_hide_later_answers() {
        let dir = tempfile::tempdir().unwrap();
        let node = studio(dir.path()).await;
        miss_two(&node).await;
        beat(&node, Some("another volume"), at(900)).await;
        // Nor is it a copy of anything in this volume.
        assert_eq!(standing(&node).await, (Pos::ZERO, at(5), 2));
        assert_eq!(node.inner.wait_durable(at(8)).await, (1, false));
        // It joined this volume and catches up from the start.
        beat(&node, None, at(6)).await;
        assert_eq!(missed(&node).await, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_repeated_or_late_ack_does_not_change_what_is_known_of_the_machine() {
        let dir = tempfile::tempdir().unwrap();
        let node = studio(dir.path()).await;
        assert!(ack(&node, at(5)).await);
        {
            let mut st = node.inner.st.lock().await;
            let written = Instant::now() - Duration::from_millis(100);
            for seq in 4..=6 {
                st.written_at.insert(at(seq), written);
            }
            st.peers.get_mut("laptop").unwrap().problem = Some("disk full".into());
        }
        for stale in [5, 4] {
            assert!(ack(&node, at(stale)).await);
            let st = node.inner.st.lock().await;
            let p = &st.peers["laptop"];
            assert_eq!(p.ack_rtt_ms, 0.0, "ack of {stale}");
            assert_eq!((p.acked, p.applied), (at(5), at(5)), "ack of {stale}");
            assert_eq!(p.problem.as_deref(), Some("disk full"), "ack of {stale}");
        }
        // News is measured, and shows that the machine recovered.
        assert!(ack(&node, at(6)).await);
        let st = node.inner.st.lock().await;
        let p = &st.peers["laptop"];
        assert!(p.ack_rtt_ms >= 100.0, "{}", p.ack_rtt_ms);
        assert_eq!((p.acked, p.applied), (at(6), at(6)));
        assert_eq!(p.problem, None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_machine_that_reconnects_is_waited_for_again() {
        // It comes back where it was, emptied, or in another volume (whose
        // positions say nothing about this one).
        for (lineage, applied, known) in [
            (None, at(5), at(5)),
            (None, Pos::ZERO, Pos::ZERO),
            (Some("another volume"), at(900), Pos::ZERO),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let node = studio(dir.path()).await;
            miss_two(&node).await;
            let h = hello(&node, lineage, applied).await;
            node.inner.peer_up(h).await;
            assert_eq!(standing(&node).await, (known, known, 0));
            assert_eq!(node.inner.wait_durable(at(8)).await, (1, false));
            assert_eq!((missed(&node).await, node.ack_waits()), (1, 3));
            // The first position past the one it came back with is news.
            let next = Pos {
                epoch: 1,
                seq: known.seq + 1,
            };
            if lineage.is_some() {
                // Still in another volume: an acknowledgement is ignored until
                // it joins this one.
                let rx = node.inner.acks.subscribe();
                assert!(!ack(&node, next).await);
                assert_eq!(standing(&node).await, (Pos::ZERO, Pos::ZERO, 1));
                assert!(!rx.has_changed().unwrap());
                beat(&node, None, Pos::ZERO).await;
            }
            assert!(ack(&node, next).await);
            assert_eq!(standing(&node).await, (next, next, 0));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn joining_another_volume_forgets_the_missed_acks() {
        let dir = tempfile::tempdir().unwrap();
        let node = studio(dir.path()).await;
        miss_two(&node).await;
        let h = hello(&node, Some("another volume"), at(900)).await;
        node.inner.join_lineage(h).await;
        assert_eq!(standing(&node).await, (Pos::ZERO, Pos::ZERO, 0));
    }

    /// The studio dials the laptop, which answers with `h`. Returns the
    /// laptop's end of the link and the requests that arrive on it.
    async fn connect(
        node: &ReplicaNode,
        dialed: &mut UnboundedReceiver<(String, Stream)>,
        h: Hello,
    ) -> (Arc<Link>, UnboundedReceiver<Frame>) {
        let hello = Frame {
            id: 0,
            re: None,
            msg: Msg::Hello(h),
        };
        let answer = async {
            let (_, mut stream) = dialed.recv().await.unwrap();
            wire::read(&mut stream).await.unwrap().unwrap();
            let bytes = wire::encode(&hello, &[]).unwrap();
            stream.write_all(&bytes).await.unwrap();
            stream
        };
        let (up, stream) = tokio::join!(node.inner.dial_chan("laptop", Chan::Control), answer);
        up.unwrap();
        let (tx, requests) = unbounded_channel();
        let handler: Handler = Arc::new(move |_, frame, _| {
            let _ = tx.send(frame);
            Box::pin(async {})
        });
        let link = Link::spawn(
            stream,
            "studio".into(),
            "studio".into(),
            Chan::Control,
            false,
            Arc::default(),
            handler,
            |_| {},
        );
        (link, requests)
    }

    /// One record in the studio's log, for the laptop to miss.
    async fn write_one(node: &ReplicaNode) {
        let mut st = node.inner.st.lock().await;
        let op = Op::Delete {
            key: "a".into(),
            version: "v".into(),
            prev: None,
        };
        assert_eq!(node.inner.commit_locked(&mut st, op).unwrap(), at(1));
    }

    /// Nothing arrives, for ten rounds of the shipping loop and a half.
    async fn assert_quiet(requests: &mut UnboundedReceiver<Frame>) {
        let r = tokio::time::timeout(Duration::from_millis(1050), requests.recv()).await;
        assert!(r.is_err(), "sent {r:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_is_shipped_to_another_volume_until_it_joins() {
        // What the laptop lacks is in the log, or takes a snapshot.
        for trimmed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let net = SimNet::new();
            let (_laptop, mut dialed) = net.join("laptop");
            let node = studio_on(&net, dir.path()).await;
            write_one(&node).await;
            if trimmed {
                node.inner.st.lock().await.log.reset_to(at(1)).unwrap();
            }
            let eras = node.inner.st.lock().await.eras.clone();
            tokio::spawn(node.inner.clone().ship_all_loop());

            let h = hello(&node, Some("another volume"), at(900)).await;
            let (laptop, mut requests) = connect(&node, &mut dialed, h).await;
            assert_quiet(&mut requests).await;
            beat(&node, Some("another volume"), at(901)).await;
            assert_quiet(&mut requests).await;
            // Nor by a round that was already under way.
            node.inner.ship_until_idle("laptop").await;
            assert_quiet(&mut requests).await;
            assert_eq!(node.inner.st.lock().await.eras, eras);

            // It joined: shipping resumes at once, from the start.
            let joined = tokio::time::Instant::now();
            beat(&node, None, Pos::ZERO).await;
            let f = requests.recv().await.unwrap();
            assert!(joined.elapsed() < Duration::from_millis(20));
            match &f.msg {
                Msg::Append { records, .. } if !trimmed => assert_eq!(records[0].pos, at(1)),
                Msg::Snapshot { at: pos } if trimmed => assert_eq!(*pos, at(1)),
                other => panic!("sent {other:?}"),
            }
            laptop.reply(f.id, Msg::Ack { applied: at(1) }, &[]);
            assert_quiet(&mut requests).await;
            assert_eq!(standing(&node).await, (at(1), at(1), 0));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_eras_of_another_volume_are_not_adopted() {
        // The laptop refuses an append, having changed volume or not since
        // it was sent.
        for (lineage, owner) in [(Some("another volume"), "studio"), (None, "laptop")] {
            let dir = tempfile::tempdir().unwrap();
            let net = SimNet::new();
            let (_laptop, mut dialed) = net.join("laptop");
            let node = studio_on(&net, dir.path()).await;
            write_one(&node).await;
            tokio::spawn(node.inner.clone().ship_all_loop());
            let h = hello(&node, None, Pos::ZERO).await;
            let (laptop, mut requests) = connect(&node, &mut dialed, h).await;
            let f = requests.recv().await.unwrap();
            assert!(matches!(f.msg, Msg::Append { .. }), "sent {f:?}");
            beat(&node, lineage, Pos::ZERO).await;
            let eras = vec![EraRec {
                epoch: 9,
                owner: "laptop".into(),
                base: at(1),
                at_ms: 0,
            }];
            laptop.reply(f.id, Msg::Fenced { eras }, &[]);
            assert_quiet(&mut requests).await;
            assert_eq!(node.inner.st.lock().await.eras.owner(), owner);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_in_flight_reply_after_a_lineage_change_is_ignored() {
        // Either the laptop moved to another volume, or both machines did,
        // while an append or snapshot was still in flight.
        for both_moved in [false, true] {
            for (trimmed, kind) in [
                (false, "ack"),
                (false, "behind"),
                (false, "fenced"),
                (true, "ack"),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let net = SimNet::new();
                let (_laptop, mut dialed) = net.join("laptop");
                let node = studio_on(&net, dir.path()).await;
                write_one(&node).await;
                if trimmed {
                    node.inner.st.lock().await.log.reset_to(at(1)).unwrap();
                }
                let h = hello(&node, None, Pos::ZERO).await;
                let (laptop, mut requests) = connect(&node, &mut dialed, h).await;
                let inner = node.inner.clone();
                let ship = tokio::spawn(async move { inner.ship_until_idle("laptop").await });
                let f = requests.recv().await.unwrap();
                match &f.msg {
                    Msg::Append { .. } if !trimmed => {}
                    Msg::Snapshot { .. } if trimmed => {}
                    other => panic!("sent {other:?}"),
                }
                if both_moved {
                    let h = hello(&node, Some("another volume"), Pos::ZERO).await;
                    node.inner.join_lineage(h).await;
                }
                beat(&node, Some("another volume"), Pos::ZERO).await;
                let rx = node.inner.acks.subscribe();
                let reply = match kind {
                    "ack" => Msg::Ack { applied: at(1) },
                    "behind" => Msg::Behind { applied: at(1) },
                    "fenced" => Msg::Fenced {
                        eras: vec![EraRec {
                            epoch: 9,
                            owner: "laptop".into(),
                            base: at(1),
                            at_ms: 0,
                        }],
                    },
                    _ => unreachable!(),
                };
                laptop.reply(f.id, reply, &[]);
                tokio::time::timeout(Duration::from_secs(1), ship)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(
                    requests.try_recv().is_err(),
                    "{both_moved}/{trimmed}/{kind}"
                );
                assert_eq!(
                    standing(&node).await,
                    (Pos::ZERO, Pos::ZERO, 0),
                    "{both_moved}/{trimmed}/{kind}"
                );
                assert!(!rx.has_changed().unwrap(), "{both_moved}/{trimmed}/{kind}");
                assert_eq!(
                    node.inner.st.lock().await.eras.owner(),
                    "studio",
                    "{both_moved}/{trimmed}/{kind}"
                );
            }
        }
    }
}
