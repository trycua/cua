// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The owner side of replication: ship the log to every machine that holds
//! a copy, resuming from what each has applied.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::node::{Inner, State, save_eras};
use super::oplog::Op;
use super::roles::Role;
use super::wire::{Msg, RecordW};
use crate::backend::Backend;

/// Per-peer shipper slot: absence means idle, `Running` means a task is
/// active, and `Again` means another wake arrived while it was active so it
/// must re-check before leaving the map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ShipState {
    Running,
    Again,
}

pub(super) type Shipping = std::sync::Mutex<HashMap<String, ShipState>>;

/// Round-trip time sample carried by an acknowledgement.
#[derive(Clone, Copy, Debug)]
enum RttSample {
    /// Do not update `ack_rtt_ms` (for example, a full-volume snapshot).
    None,
    /// A single inline record append (or delete): full moving-average sample.
    Single(f64),
    /// A multi-record append or a single put whose body must be pulled: only
    /// lowers `ack_rtt_ms` when faster, so catch-up batches and bulk transfers
    /// do not make a peer look too slow for small single writes.
    Batch(f64),
}

struct ShipSlot {
    inner: Arc<Inner>,
    peer: String,
    active: bool,
}

impl ShipSlot {
    /// Consumes a pending re-run mark, or removes the peer from the shipping
    /// map so the next wake spawns a fresh shipper.
    fn finish_or_repeat(&mut self) -> bool {
        let mut m = self.inner.shipping.lock().expect("shipping");
        if let Some(state) = m.get_mut(&self.peer)
            && *state == ShipState::Again
        {
            *state = ShipState::Running;
            return true;
        }
        m.remove(&self.peer);
        self.active = false;
        false
    }
}

impl Drop for ShipSlot {
    fn drop(&mut self) {
        if self.active {
            let again = self
                .inner
                .shipping
                .lock()
                .ok()
                .and_then(|mut m| m.remove(&self.peer))
                == Some(ShipState::Again);
            if again {
                self.inner.wake.notify_one();
            }
        }
    }
}

async fn run_shipper(slot: ShipSlot) {
    slot.inner.ship_until_idle(&slot.peer).await;
    continue_shipper(slot).await;
}

async fn continue_shipper(mut slot: ShipSlot) {
    while slot.finish_or_repeat() {
        slot.inner.ship_until_idle(&slot.peer).await;
    }
}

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
                let Some(slot) = self.claim_shipper(&peer) else {
                    continue;
                };
                tokio::spawn(run_shipper(slot));
            }
        }
    }

    fn claim_shipper(self: &Arc<Self>, peer: &str) -> Option<ShipSlot> {
        let mut m = self.shipping.lock().expect("shipping");
        if let Some(state) = m.get_mut(peer) {
            *state = ShipState::Again;
            return None;
        }
        m.insert(peer.to_string(), ShipState::Running);
        Some(ShipSlot {
            inner: self.clone(),
            peer: peer.to_string(),
            active: true,
        })
    }

    async fn ship_until_idle(self: &Arc<Self>, peer: &str) {
        let mut last_acked = None;
        loop {
            if self.closed.load(Ordering::SeqCst) || self.self_away.load(Ordering::SeqCst) {
                return;
            }
            let Some(link) = self.ctl_link(peer) else {
                return;
            };
            // `None`: it needs a full copy.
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
                if st.copy.lost_log {
                    // The positions in this log may be used twice: nothing
                    // leaves until it has started over.
                    return;
                }
                let acked = p.map_or(super::era::Pos::ZERO, |p| p.acked);
                let partial = p.is_some_and(|p| p.copy_complete == Some(false));
                (
                    st.eras.epoch(),
                    st.eras.lineage.clone(),
                    acked,
                    if partial {
                        None
                    } else {
                        st.log.after(acked, self.cfg.batch)
                    },
                    st.log.tail(),
                )
            };
            if last_acked == Some(acked) {
                // No progress since the last round: wait for news.
                return;
            }
            let Some(recs) = recs else {
                // The log no longer reaches this replica, or its copy is not
                // whole: it pulls a snapshot.
                let r = link
                    .call(Msg::Snapshot { at: tail }, &[], self.cfg.data_timeout * 30)
                    .await;
                match r {
                    Ok((Msg::Ack { applied }, _)) => {
                        if !self
                            .set_acked(peer, applied, &lineage, RttSample::None)
                            .await
                        {
                            return;
                        }
                        // The records since then can follow. It counts as a
                        // copy when it next says how it stands (it may have
                        // found files the owner has never seen).
                        let mut st = self.st.lock().await;
                        if let Some(p) = st.peers.get_mut(peer) {
                            p.acked = applied;
                            p.copy_complete = None;
                        }
                    }
                    Ok((Msg::Error { message, .. }, _)) => {
                        tracing::warn!(peer, %message, "replica: a snapshot could not be applied");
                        return;
                    }
                    _ => return,
                }
                last_acked = None;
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
            // Tokio's clock so unit tests can pause and advance it cleanly.
            let t0 = tokio::time::Instant::now();
            let n_out = out.len();
            let single_bulk_pull = matches!(
                out.as_slice(),
                [RecordW {
                    op: Op::Put { .. },
                    body: None,
                    ..
                }]
            );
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
            let took = t0.elapsed();
            tracing::debug!(
                peer,
                n = n_out,
                ?took,
                ok = reply.is_ok(),
                "replica: append sent"
            );
            last_acked = Some(acked);
            match reply {
                Ok((Msg::Ack { applied }, _)) => {
                    let ms = took.as_secs_f64() * 1000.0;
                    let sample = if n_out == 1 && !single_bulk_pull {
                        RttSample::Single(ms)
                    } else {
                        RttSample::Batch(ms)
                    };
                    if !self.set_acked(peer, applied, &lineage, sample).await {
                        return;
                    }
                    if applied > acked {
                        last_acked = None;
                    }
                }
                Ok((Msg::Behind { applied }, _)) => {
                    {
                        let mut st = self.st.lock().await;
                        if !same_lineage(&st, peer, &lineage)
                            || self.beyond_partial_copy(&st, peer, applied)
                            || self.check_history(&mut st, applied)
                        {
                            return;
                        }
                        let applied = st.eras.divergence(applied).unwrap_or(applied);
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
                            self.refresh_roles(&mut st);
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

    async fn set_acked(
        self: &Arc<Self>,
        peer: &str,
        applied: super::era::Pos,
        lineage: &str,
        sample: RttSample,
    ) -> bool {
        {
            let mut st = self.st.lock().await;
            if !same_lineage(&st, peer, lineage)
                || self.beyond_partial_copy(&st, peer, applied)
                || self.check_history(&mut st, applied)
            {
                return false;
            }
            if let Some(p) = st.peers.get_mut(peer) {
                // A repeated or late acknowledgement is no measure of how
                // fast the machine answers, nor a sign that it recovered.
                if p.answer(applied) {
                    match sample {
                        RttSample::Single(ms) => {
                            p.ack_rtt_ms = Some(match p.ack_rtt_ms {
                                None => ms,
                                Some(cur) => 0.7 * cur + 0.3 * ms,
                            });
                        }
                        RttSample::Batch(ms) => {
                            if let Some(cur) = p.ack_rtt_ms
                                && ms < cur
                            {
                                p.ack_rtt_ms = Some(0.7 * cur + 0.3 * ms);
                            }
                        }
                        RttSample::None => {}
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
    use crate::backend::{Condition, ObjectMeta};
    use crate::fs::FsBackend;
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
        node.inner.peer_state(&mut st, "laptop").copy_complete = Some(true);
        drop(st);
        node
    }

    async fn ack(node: &ReplicaNode, applied: Pos) -> bool {
        ack_with(node, applied, RttSample::None).await
    }

    async fn ack_with(node: &ReplicaNode, applied: Pos, sample: RttSample) -> bool {
        let lineage = node.inner.st.lock().await.eras.lineage.clone();
        node.inner
            .set_acked("laptop", applied, &lineage, sample)
            .await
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
                copy_complete: Some(true),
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
            copy_complete: Some(true),
            pending: 0,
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
        write_up_to(node, 9).await;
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
        write_up_to(&node, 6).await;
        assert!(ack(&node, at(5)).await);
        {
            let mut st = node.inner.st.lock().await;
            st.peers.get_mut("laptop").unwrap().problem = Some("disk full".into());
        }
        for stale in [5, 4] {
            assert!(ack_with(&node, at(stale), RttSample::Single(100.0)).await);
            let st = node.inner.st.lock().await;
            let p = &st.peers["laptop"];
            assert_eq!(p.ack_rtt_ms, None, "ack of {stale}");
            assert_eq!((p.acked, p.applied), (at(5), at(5)), "ack of {stale}");
            assert_eq!(p.problem.as_deref(), Some("disk full"), "ack of {stale}");
        }
        // News is measured, and shows that the machine recovered.
        assert!(ack_with(&node, at(6), RttSample::Single(100.0)).await);
        let st = node.inner.st.lock().await;
        let p = &st.peers["laptop"];
        assert!(
            p.ack_rtt_ms.is_some_and(|ms| ms >= 100.0),
            "{:?}",
            p.ack_rtt_ms
        );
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
            // Only a machine of this volume is waited for.
            let waited = u32::from(lineage.is_none());
            let now = (missed(&node).await, node.ack_waits());
            assert_eq!(now, (waited, 2 + u64::from(waited)));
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
                assert_eq!(standing(&node).await, (Pos::ZERO, Pos::ZERO, 0));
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
        write_at(node, 1).await;
    }

    async fn write_up_to(node: &ReplicaNode, last: u64) {
        for seq in 1..=last {
            write_at(node, seq).await;
        }
    }

    async fn write_at(node: &ReplicaNode, seq: u64) {
        let mut st = node.inner.st.lock().await;
        let op = Op::Delete {
            key: format!("a-{seq}"),
            version: format!("v-{seq}"),
            prev: None,
        };
        assert_eq!(node.inner.commit_locked(&mut st, op).unwrap(), at(seq));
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
            laptop.reply(f.id, Msg::Ack { applied: at(1) }, &[]).await;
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
            laptop.reply(f.id, Msg::Fenced { eras }, &[]).await;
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
                laptop.reply(f.id, reply, &[]).await;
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

    #[tokio::test(start_paused = true)]
    async fn a_wake_while_a_shipper_is_finishing_does_not_wait_for_the_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let net = SimNet::new();
        let (_laptop, mut dialed) = net.join("laptop");
        let node = studio_on(&net, dir.path()).await;
        tokio::spawn(node.inner.clone().ship_all_loop());
        let h = hello(&node, None, Pos::ZERO).await;
        let (laptop, mut requests) = connect(&node, &mut dialed, h).await;
        // Let the initial wake from `connect` drain against the empty log.
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(node.inner.shipping.lock().unwrap().is_empty());

        // Enter the exact window after `ship_until_idle` drops `st` on an
        // empty log and before the shipper releases its slot.
        let slot = node.inner.claim_shipper("laptop").unwrap();
        slot.inner.ship_until_idle("laptop").await;

        write_at(&node, 1).await;
        node.inner.wake.notify_one();
        // Let `ship_all_loop` handle the wake and go back to sleep well
        // before the 100 ms fallback timer fires.
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(
            requests.try_recv().is_err(),
            "a second concurrent shipper must not be spawned"
        );
        assert_eq!(
            node.inner.shipping.lock().unwrap().get("laptop").copied(),
            Some(ShipState::Again)
        );

        let released = tokio::time::Instant::now();
        let finish = tokio::spawn(continue_shipper(slot));
        let f = tokio::time::timeout(Duration::from_millis(20), requests.recv())
            .await
            .expect("stalled waiting for fallback timer")
            .unwrap();
        assert!(
            released.elapsed() < Duration::from_millis(20),
            "stalled for {:?}",
            released.elapsed()
        );
        assert!(
            matches!(&f.msg, Msg::Append { records, .. } if records.len() == 1 && records[0].pos == at(1)),
            "sent {f:?}"
        );
        laptop.reply(f.id, Msg::Ack { applied: at(1) }, &[]).await;
        tokio::time::timeout(Duration::from_secs(1), finish)
            .await
            .unwrap()
            .unwrap();
        assert!(node.inner.shipping.lock().unwrap().is_empty());

        // Dropping a slot directly (as on panic or cancellation) also frees
        // the peer so a later wake ships immediately.
        let abandoned = node.inner.claim_shipper("laptop").unwrap();
        drop(abandoned);
        assert!(node.inner.shipping.lock().unwrap().is_empty());

        let written = tokio::time::Instant::now();
        write_at(&node, 2).await;
        node.inner.wake.notify_one();
        let f2 = tokio::time::timeout(Duration::from_millis(20), requests.recv())
            .await
            .expect("shipper stayed wedged after drop")
            .unwrap();
        assert!(
            written.elapsed() < Duration::from_millis(20),
            "stalled for {:?}",
            written.elapsed()
        );
        assert!(
            matches!(&f2.msg, Msg::Append { records, .. } if records.len() == 1 && records[0].pos == at(2)),
            "sent {f2:?}"
        );
        laptop.reply(f2.id, Msg::Ack { applied: at(2) }, &[]).await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(node.inner.shipping.lock().unwrap().is_empty());

        // Dropping a slot marked Again must re-notify the shipping loop so the
        // pending work does not wait for the 100 ms fallback timer.
        let abandoned_again = node.inner.claim_shipper("laptop").unwrap();
        write_at(&node, 3).await;
        node.inner.wake.notify_one();
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(requests.try_recv().is_err());
        assert_eq!(
            node.inner.shipping.lock().unwrap().get("laptop").copied(),
            Some(ShipState::Again)
        );
        let dropped = tokio::time::Instant::now();
        drop(abandoned_again);
        assert!(node.inner.shipping.lock().unwrap().is_empty());
        let f3 = tokio::time::timeout(Duration::from_millis(20), requests.recv())
            .await
            .expect("dropping an Again slot must re-notify the shipping loop")
            .unwrap();
        assert!(
            dropped.elapsed() < Duration::from_millis(20),
            "stalled for {:?}",
            dropped.elapsed()
        );
        assert!(
            matches!(&f3.msg, Msg::Append { records, .. } if records.len() == 1 && records[0].pos == at(3)),
            "sent {f3:?}"
        );
        laptop.reply(f3.id, Msg::Ack { applied: at(3) }, &[]).await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(node.inner.shipping.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn queued_age_batches_and_snapshots_do_not_poison_ack_rtt() {
        let dir = tempfile::tempdir().unwrap();
        let net = SimNet::new();
        let (_laptop, mut dialed) = net.join("laptop");
        let node = studio_on(&net, dir.path()).await;
        let h = hello(&node, None, Pos::ZERO).await;
        let (laptop, mut requests) = connect(&node, &mut dialed, h).await;
        let rtt = async || node.inner.st.lock().await.peers["laptop"].ack_rtt_ms;
        assert_eq!(rtt().await, None);

        // A record that sat queued while the peer was away or in another
        // volume is timed from when the append is sent, not from commit time.
        write_at(&node, 1).await;
        tokio::time::sleep(Duration::from_secs(10)).await;
        let inner = node.inner.clone();
        let ship = tokio::spawn(async move { inner.ship_until_idle("laptop").await });
        let f = requests.recv().await.unwrap();
        tokio::time::sleep(Duration::from_millis(4)).await;
        laptop.reply(f.id, Msg::Ack { applied: at(1) }, &[]).await;
        tokio::time::timeout(Duration::from_secs(1), ship)
            .await
            .unwrap()
            .unwrap();
        let cur = rtt().await.unwrap();
        assert!((cur - 4.0).abs() < 0.01, "rtt={cur}");

        // A slow multi-record catch-up batch does not inflate ack_rtt_ms.
        write_at(&node, 2).await;
        write_at(&node, 3).await;
        let inner = node.inner.clone();
        let ship = tokio::spawn(async move { inner.ship_until_idle("laptop").await });
        let f = requests.recv().await.unwrap();
        assert!(matches!(&f.msg, Msg::Append { records, .. } if records.len() == 2));
        tokio::time::sleep(Duration::from_millis(50)).await;
        laptop.reply(f.id, Msg::Ack { applied: at(3) }, &[]).await;
        tokio::time::timeout(Duration::from_secs(1), ship)
            .await
            .unwrap()
            .unwrap();
        let cur = rtt().await.unwrap();
        assert!((cur - 4.0).abs() < 0.01, "rtt={cur}");

        // A full snapshot does not inflate ack_rtt_ms either.
        node.inner.st.lock().await.log.reset_to(at(4)).unwrap();
        let inner = node.inner.clone();
        let ship = tokio::spawn(async move { inner.ship_until_idle("laptop").await });
        let f = requests.recv().await.unwrap();
        assert!(matches!(&f.msg, Msg::Snapshot { at: p } if *p == at(4)));
        tokio::time::sleep(Duration::from_millis(50)).await;
        laptop.reply(f.id, Msg::Ack { applied: at(4) }, &[]).await;
        tokio::time::timeout(Duration::from_secs(1), ship)
            .await
            .unwrap()
            .unwrap();
        let cur = rtt().await.unwrap();
        assert!((cur - 4.0).abs() < 0.01, "rtt={cur}");

        // A genuinely slow single-record append raises ack_rtt_ms past half
        // of ack_wait (20 ms), so writes stop waiting for the peer.
        write_at(&node, 5).await;
        let inner = node.inner.clone();
        let ship = tokio::spawn(async move { inner.ship_until_idle("laptop").await });
        let f = requests.recv().await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        laptop.reply(f.id, Msg::Ack { applied: at(5) }, &[]).await;
        tokio::time::timeout(Duration::from_secs(1), ship)
            .await
            .unwrap()
            .unwrap();
        let high = rtt().await.unwrap();
        assert!(high > 10.0, "rtt={high}");
        let before_waits = node.ack_waits();
        assert_eq!(node.inner.wait_durable(at(6)).await, (1, false));
        assert_eq!(node.ack_waits(), before_waits);

        // A fast batch pulls an elevated ack_rtt_ms back down.
        write_at(&node, 6).await;
        write_at(&node, 7).await;
        let inner = node.inner.clone();
        let ship = tokio::spawn(async move { inner.ship_until_idle("laptop").await });
        let f = requests.recv().await.unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
        laptop.reply(f.id, Msg::Ack { applied: at(7) }, &[]).await;
        tokio::time::timeout(Duration::from_secs(1), ship)
            .await
            .unwrap()
            .unwrap();
        let cur = rtt().await.unwrap();
        assert!(cur < high, "rtt={cur} high={high}");

        // Reconnecting clears the previous connection's RTT estimate.
        let h = hello(&node, None, at(7)).await;
        node.inner.peer_up(h).await;
        assert_eq!(rtt().await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn zero_and_sub_ms_rtt_samples_do_not_collide_with_unset() {
        let dir = tempfile::tempdir().unwrap();
        let net = SimNet::new();
        let (_laptop, mut dialed) = net.join("laptop");
        let node = studio_on(&net, dir.path()).await;
        let rtt = async || node.inner.st.lock().await.peers["laptop"].ack_rtt_ms;

        write_up_to(&node, 3).await;
        assert_eq!(rtt().await, None);
        // A batch sample does not initialize an unset estimate.
        assert!(ack_with(&node, at(1), RttSample::Batch(50.0)).await);
        assert_eq!(rtt().await, None);

        // A 0.0 ms single sample sets Some(0.0) so a subsequent 210.0 ms sample
        // is EWMA-smoothed (~63.0 ms) instead of jumping directly to 210.0 ms.
        assert!(ack_with(&node, at(2), RttSample::Single(0.0)).await);
        assert_eq!(rtt().await, Some(0.0));
        assert!(ack_with(&node, at(3), RttSample::Single(210.0)).await);
        let cur = rtt().await.unwrap();
        assert!((cur - 63.0).abs() < 0.01, "rtt={cur}");

        // A live Append RPC preserves fractional milliseconds instead of
        // truncating to whole milliseconds.
        let h = hello(&node, None, at(3)).await;
        let (laptop, mut requests) = connect(&node, &mut dialed, h).await;
        assert_eq!(rtt().await, None);
        node.inner.st.lock().await.log.reset_to(at(3)).unwrap();
        write_at(&node, 4).await;
        let inner = node.inner.clone();
        let ship = tokio::spawn(async move { inner.ship_until_idle("laptop").await });
        let f = requests.recv().await.unwrap();
        // `advance` shifts the paused clock by an exact fractional millisecond;
        // SimNet's `sleep_until` may still step by a 1 ms timer-wheel tick, so
        // check that the 0.5 ms fractional component is preserved.
        tokio::time::advance(Duration::from_micros(500)).await;
        laptop.reply(f.id, Msg::Ack { applied: at(4) }, &[]).await;
        tokio::time::timeout(Duration::from_secs(1), ship)
            .await
            .unwrap()
            .unwrap();
        let frac_ms = rtt().await.unwrap();
        assert!(
            (0.5..=2.0).contains(&frac_ms) && (frac_ms.fract() - 0.5).abs() < 0.01,
            "rtt={frac_ms}"
        );

        // Joining another lineage clears the RTT estimate back to None.
        let h = hello(&node, Some("another volume"), at(10)).await;
        node.inner.join_lineage(h).await;
        assert_eq!(rtt().await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn single_bulk_pull_put_is_classified_as_batch_rtt() {
        let dir = tempfile::tempdir().unwrap();
        let net = SimNet::new();
        let (_laptop, mut dialed) = net.join("laptop");
        let node = studio_on(&net, dir.path()).await;
        let h = hello(&node, None, Pos::ZERO).await;
        let (laptop, mut requests) = connect(&node, &mut dialed, h).await;
        let rtt = async || node.inner.st.lock().await.peers["laptop"].ack_rtt_ms;

        // A slow single bulk-pull Put (body.is_none()) while unset leaves RTT None.
        let large_size = node.inner.cfg.inline_max as u64 + 1;
        {
            let mut st = node.inner.st.lock().await;
            let op = Op::Put {
                meta: ObjectMeta {
                    key: "big-0".into(),
                    size: large_size,
                    etag: "e0".into(),
                    version: "v0".into(),
                    modified_ms: 0,
                },
                prev: None,
            };
            assert_eq!(node.inner.commit_locked(&mut st, op).unwrap(), at(1));
        }
        let inner = node.inner.clone();
        let ship = tokio::spawn(async move { inner.ship_until_idle("laptop").await });
        let f = requests.recv().await.unwrap();
        assert!(
            matches!(&f.msg, Msg::Append { records, .. } if records.len() == 1 && records[0].body.is_none()),
            "sent {f:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        laptop.reply(f.id, Msg::Ack { applied: at(1) }, &[]).await;
        tokio::time::timeout(Duration::from_secs(1), ship)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rtt().await, None);

        // A single inline Put still counts as a full Single sample.
        let meta = node
            .inner
            .store
            .put("small", b"tiny".to_vec(), Condition::None)
            .await
            .unwrap();
        {
            let mut st = node.inner.st.lock().await;
            let op = Op::Put { meta, prev: None };
            assert_eq!(node.inner.commit_locked(&mut st, op).unwrap(), at(2));
        }
        let inner = node.inner.clone();
        let ship = tokio::spawn(async move { inner.ship_until_idle("laptop").await });
        let f = requests.recv().await.unwrap();
        assert!(
            matches!(&f.msg, Msg::Append { records, .. } if records.len() == 1 && records[0].body.is_some()),
            "sent {f:?}"
        );
        tokio::time::sleep(Duration::from_millis(4)).await;
        laptop.reply(f.id, Msg::Ack { applied: at(2) }, &[]).await;
        tokio::time::timeout(Duration::from_secs(1), ship)
            .await
            .unwrap()
            .unwrap();
        let cur = rtt().await.unwrap();
        assert!((cur - 4.0).abs() < 0.01, "rtt={cur}");

        // A slow single bulk-pull Put does not inflate an existing RTT estimate.
        {
            let mut st = node.inner.st.lock().await;
            let op = Op::Put {
                meta: ObjectMeta {
                    key: "big-1".into(),
                    size: large_size,
                    etag: "e1".into(),
                    version: "v1".into(),
                    modified_ms: 0,
                },
                prev: None,
            };
            assert_eq!(node.inner.commit_locked(&mut st, op).unwrap(), at(3));
        }
        let inner = node.inner.clone();
        let ship = tokio::spawn(async move { inner.ship_until_idle("laptop").await });
        let f = requests.recv().await.unwrap();
        assert!(
            matches!(&f.msg, Msg::Append { records, .. } if records.len() == 1 && records[0].body.is_none()),
            "sent {f:?}"
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
        laptop.reply(f.id, Msg::Ack { applied: at(3) }, &[]).await;
        tokio::time::timeout(Duration::from_secs(1), ship)
            .await
            .unwrap()
            .unwrap();
        let cur = rtt().await.unwrap();
        assert!((cur - 4.0).abs() < 0.01, "rtt={cur}");

        // A fast single bulk-pull Put pulls an elevated RTT estimate back down.
        write_at(&node, 4).await;
        let inner = node.inner.clone();
        let ship = tokio::spawn(async move { inner.ship_until_idle("laptop").await });
        let f = requests.recv().await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        laptop.reply(f.id, Msg::Ack { applied: at(4) }, &[]).await;
        tokio::time::timeout(Duration::from_secs(1), ship)
            .await
            .unwrap()
            .unwrap();
        let high = rtt().await.unwrap();
        assert!(high > 10.0, "rtt={high}");

        {
            let mut st = node.inner.st.lock().await;
            let op = Op::Put {
                meta: ObjectMeta {
                    key: "big-2".into(),
                    size: large_size,
                    etag: "e2".into(),
                    version: "v2".into(),
                    modified_ms: 0,
                },
                prev: None,
            };
            assert_eq!(node.inner.commit_locked(&mut st, op).unwrap(), at(5));
        }
        let inner = node.inner.clone();
        let ship = tokio::spawn(async move { inner.ship_until_idle("laptop").await });
        let f = requests.recv().await.unwrap();
        assert!(
            matches!(&f.msg, Msg::Append { records, .. } if records.len() == 1 && records[0].body.is_none()),
            "sent {f:?}"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
        laptop.reply(f.id, Msg::Ack { applied: at(5) }, &[]).await;
        tokio::time::timeout(Duration::from_secs(1), ship)
            .await
            .unwrap()
            .unwrap();
        let cur = rtt().await.unwrap();
        assert!(cur < high, "rtt={cur} high={high}");
    }

    /// The laptop's copy counts only once it is whole, the laptop has nothing
    /// of its own to settle, and it says so itself.
    #[tokio::test(start_paused = true)]
    async fn a_copy_that_is_not_whole_or_not_settled_is_not_counted() {
        for (whole, pending, counts) in [
            (Some(true), 0, true),
            (Some(true), 1, false),
            (Some(false), 0, false),
            (None, 0, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let node = studio(dir.path()).await;
            write_one(&node).await;
            let mut h = hello(&node, None, at(1)).await;
            (h.copy_complete, h.pending) = (whole, pending);
            node.inner.peer_up(h).await;
            let want = if counts { (2, true) } else { (1, false) };
            assert_eq!(node.inner.wait_durable(at(1)).await, want);
            // Nor waited for.
            node.inner.wait_durable(at(2)).await;
            assert_eq!(node.ack_waits(), u64::from(counts));
            let s = node.status().await;
            assert_eq!(s.copies_now, want.0, "{whole:?}/{pending}");
            assert_eq!(s.unreplicated == 0, counts, "{whole:?}/{pending}");
            assert_eq!(s.peers[0].lag == 0, counts, "{whole:?}/{pending}");
        }
    }

    /// A laptop still copying is sent a full copy, however far it says it is.
    #[tokio::test(start_paused = true)]
    async fn a_machine_whose_copy_is_not_whole_gets_a_full_one() {
        let dir = tempfile::tempdir().unwrap();
        let net = SimNet::new();
        let (_laptop, mut dialed) = net.join("laptop");
        let node = studio_on(&net, dir.path()).await;
        write_one(&node).await;
        let mut h = hello(&node, None, at(1)).await;
        h.copy_complete = Some(false);
        let (laptop, mut requests) = connect(&node, &mut dialed, h).await;
        let inner = node.inner.clone();
        let ship = tokio::spawn(async move { inner.ship_until_idle("laptop").await });
        let f = requests.recv().await.unwrap();
        assert_eq!(f.msg, Msg::Snapshot { at: at(1) });
        laptop.reply(f.id, Msg::Ack { applied: at(1) }, &[]).await;
        ship.await.unwrap();
        assert!(requests.try_recv().is_err(), "sent once");
        // Its answer is not yet its word that nothing waits there.
        assert_eq!(node.status().await.copies_now, 1);
        beat(&node, None, at(1)).await;
        assert_eq!(node.status().await.copies_now, 2);
    }

    /// The laptop holds records the studio's log no longer has. However the
    /// studio hears of it, that is no copy of what the studio wrote: a new
    /// era begins, and the laptop has to copy everything.
    #[tokio::test(start_paused = true)]
    async fn a_replica_ahead_of_the_owner_starts_a_new_era_and_a_full_copy() {
        for how in ["hello", "beat", "ack"] {
            let dir = tempfile::tempdir().unwrap();
            let net = SimNet::new();
            let (_laptop, mut dialed) = net.join("laptop");
            let node = studio_on(&net, dir.path()).await;
            write_up_to(&node, 3).await;
            let from = if how == "hello" { at(5) } else { at(3) };
            let h = hello(&node, None, from).await;
            let (_link, mut requests) = connect(&node, &mut dialed, h).await;
            match how {
                "beat" => beat(&node, None, at(5)).await,
                "ack" => assert!(!ack(&node, at(5)).await),
                _ => {}
            }
            let floor = Pos { epoch: 2, seq: 0 };
            {
                let st = node.inner.st.lock().await;
                assert_eq!(st.eras.epoch(), 2, "{how}");
                assert_eq!((st.eras.owner(), st.eras.current().base), ("studio", at(3)));
                assert_eq!((st.log.tail(), st.log.floor()), (floor, floor));
                // The laptop's last two are its divergent tail.
                assert_eq!(st.eras.divergence(at(5)), Some(at(3)));
            }
            for seq in 1..=5 {
                assert_eq!(node.inner.wait_durable(at(seq)).await, (1, false), "{how}");
            }
            let s = node.status().await;
            assert_eq!(s.copies_now, 1, "{how}");
            assert!(s.unreplicated > 0, "{how}");
            // It is told of the era, and to copy in full.
            let inner = node.inner.clone();
            tokio::spawn(async move { inner.ship_until_idle("laptop").await });
            let (mut told, mut copies) = (false, false);
            while !(told && copies) {
                match requests.recv().await.unwrap().msg {
                    Msg::Era { recs } => told = recs.last().unwrap().epoch == 2,
                    Msg::Snapshot { at } => copies = at == floor,
                    other => panic!("sent {other:?}"),
                }
            }
            // Its word from before the era does not start another one.
            beat(&node, None, at(5)).await;
            assert_eq!(node.inner.st.lock().await.eras.epoch(), 2, "{how}");
        }
    }

    /// The log ended in half a line, or was gone. No other machine is asked
    /// before one is met; then every copy starts over.
    #[tokio::test(start_paused = true)]
    async fn a_log_cut_short_starts_a_new_era_when_another_machine_is_met() {
        for gone in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let node = studio(dir.path()).await;
            write_up_to(&node, 3).await;
            drop(node);
            let log = dir.path().join("replica/oplog.jsonl");
            if gone {
                std::fs::remove_file(&log).unwrap();
            } else {
                let mut bytes = std::fs::read(&log).unwrap();
                bytes.extend_from_slice(b"{\"pos\":{\"ep");
                std::fs::write(&log, bytes).unwrap();
            }
            // Remembered across one more restart.
            drop(studio(dir.path()).await);
            let node = studio(dir.path()).await;
            let tail = if gone { at(0) } else { at(3) };
            assert_eq!(node.inner.st.lock().await.log.tail(), tail);
            assert_eq!(node.inner.st.lock().await.eras.epoch(), 1);
            let h = hello(&node, None, at(3)).await;
            node.inner.peer_up(h).await;
            assert_eq!(node.status().await.copies_now, 1);
            {
                let st = node.inner.st.lock().await;
                let floor = Pos { epoch: 2, seq: 0 };
                assert_eq!((st.eras.epoch(), st.log.floor()), (2, floor));
                assert!(st.log.after(st.peers["laptop"].acked, 1).is_none());
            }
            // Once.
            beat(&node, None, at(3)).await;
            drop(node);
            let node = studio(dir.path()).await;
            beat(&node, None, at(3)).await;
            assert_eq!(node.inner.st.lock().await.eras.epoch(), 2);
        }
    }

    /// The disk refuses the new log: one era, not one with every heartbeat,
    /// and no copy counts until it is done.
    #[tokio::test(start_paused = true)]
    async fn a_new_era_that_cannot_be_finished_is_not_started_again() {
        let dir = tempfile::tempdir().unwrap();
        let node = studio(dir.path()).await;
        write_up_to(&node, 3).await;
        let in_the_way = node.inner.dir.join("oplog.tmp");
        std::fs::create_dir(&in_the_way).unwrap();
        for _ in 0..5 {
            beat(&node, None, at(5)).await;
            assert_eq!(node.status().await.copies_now, 1);
            // Not even one that says it is where the old log ends.
            beat(&node, None, at(3)).await;
            assert_eq!(node.status().await.copies_now, 1);
        }
        assert_eq!(node.inner.st.lock().await.eras.epoch(), 2);
        std::fs::remove_dir(&in_the_way).unwrap();
        beat(&node, None, at(5)).await;
        let st = node.inner.st.lock().await;
        let floor = Pos { epoch: 2, seq: 0 };
        assert_eq!((st.eras.epoch(), st.log.floor()), (2, floor));
        assert!(!st.copy.lost_log);
    }

    #[tokio::test]
    async fn a_damaged_or_unreadable_log_does_not_open() {
        for unreadable in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let node = studio(dir.path()).await;
            write_up_to(&node, 3).await;
            drop(node);
            let log = dir.path().join("replica/oplog.jsonl");
            if unreadable {
                std::fs::remove_file(&log).unwrap();
                std::fs::create_dir(&log).unwrap();
            } else {
                let text = std::fs::read_to_string(&log).unwrap();
                std::fs::write(&log, text.replacen("a-2", "a-2\"{", 1)).unwrap();
            }
            let (transport, _) = SimNet::new().join("studio");
            let r = ReplicaNode::open(
                Config::fast(),
                "studio",
                "studio",
                dir.path(),
                FsBackend::new(dir.path().join("data")),
                Arc::new(transport),
                vec![],
            )
            .await;
            assert!(r.unwrap_err().to_string().contains("replication log"));
        }
    }

    /// While the log cannot start over, nothing is written in the new era and
    /// nothing is shipped from the old log, also after a restart. A write
    /// finishes it, without waiting for another machine.
    #[tokio::test(start_paused = true)]
    async fn an_owner_whose_log_has_yet_to_start_over_takes_no_writes() {
        for restart in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let net = SimNet::new();
            let (_laptop, mut dialed) = net.join("laptop");
            let mut node = studio_on(&net, dir.path()).await;
            write_up_to(&node, 3).await;
            let in_the_way = node.inner.dir.join("oplog.tmp");
            std::fs::create_dir(&in_the_way).unwrap();
            let h = hello(&node, None, at(5)).await;
            let (_link, mut requests) = connect(&node, &mut dialed, h).await;
            if restart {
                drop(node);
                node = studio(dir.path()).await;
            } else {
                // The old log has two records the laptop says it lacks.
                beat(&node, None, at(1)).await;
                let inner = node.inner.clone();
                tokio::spawn(async move { inner.ship_until_idle("laptop").await });
                assert_quiet(&mut requests).await;
            }
            let write = async || {
                let b = node.backend();
                b.put("a", b"a".to_vec(), Condition::None).await
            };
            for _ in 0..2 {
                write().await.unwrap_err();
                let st = node.inner.st.lock().await;
                assert_eq!((st.eras.epoch(), st.log.tail()), (2, at(3)));
                assert!(st.copy.lost_log);
            }
            std::fs::remove_dir(&in_the_way).unwrap();
            write().await.unwrap();
            let st = node.inner.st.lock().await;
            assert_eq!(st.eras.epoch(), 2);
            assert_eq!(st.log.tail(), Pos { epoch: 2, seq: 1 });
            assert_eq!(st.log.floor(), Pos { epoch: 2, seq: 0 });
            assert!(!st.copy.lost_log);
        }
    }

    /// The studio took the volume in era 2 and its log lost every record of
    /// it. The laptop may hold one: era 2 is not used again.
    #[tokio::test(start_paused = true)]
    async fn an_era_that_may_have_had_records_is_not_used_to_start_over() {
        let dir = tempfile::tempdir().unwrap();
        let node = studio(dir.path()).await;
        write_up_to(&node, 3).await;
        {
            let mut st = node.inner.st.lock().await;
            st.eras.adopt(EraRec {
                epoch: 2,
                owner: "studio".into(),
                base: at(3),
                at_ms: 0,
            });
            st.copy.lost_log = true;
        }
        beat(&node, None, at(3)).await;
        assert_eq!(node.inner.st.lock().await.eras.epoch(), 3);
    }

    /// A machine that is still copying may say where the log of the volume it
    /// left had got to. That is no news of records lost here.
    #[tokio::test(start_paused = true)]
    async fn the_position_of_a_copy_that_is_not_whole_starts_no_era() {
        let dir = tempfile::tempdir().unwrap();
        let node = studio(dir.path()).await;
        write_up_to(&node, 3).await;
        let far = Pos { epoch: 7, seq: 100 };
        let mut h = hello(&node, None, far).await;
        h.copy_complete = Some(false);
        node.inner.peer_up(h).await;
        assert!(!ack(&node, far).await);
        {
            let st = node.inner.st.lock().await;
            assert_eq!((st.eras.epoch(), st.log.tail()), (1, at(3)));
        }
        assert_eq!(standing(&node).await, (Pos::ZERO, Pos::ZERO, 0));
        // Later answers are not hidden by it.
        assert!(ack(&node, at(3)).await);
        assert_eq!(standing(&node).await.1, at(3));
    }

    /// Adopting a later era on a heartbeat refreshes roles right away.
    #[tokio::test(start_paused = true)]
    async fn a_heartbeat_with_a_new_owner_refreshes_roles() {
        let dir = tempfile::tempdir().unwrap();
        let node = studio(dir.path()).await;
        {
            let mut st = node.inner.st.lock().await;
            st.copy.lost_log = true;
            node.inner.refresh_roles(&mut st);
        }
        assert!(!node.backend().remote());
        let mut eras = node.inner.st.lock().await.eras.recs.clone();
        eras.push(EraRec {
            epoch: 2,
            owner: "laptop".into(),
            base: Pos::ZERO,
            at_ms: 0,
        });
        let b = Beat {
            epoch: 2,
            owner: "laptop".into(),
            // Empty lineage skips `check_history`, so only `refresh_roles` runs.
            lineage: String::new(),
            eras,
            problem: None,
            applied: Pos::ZERO,
            tail: Pos::ZERO,
            facts: Facts::default(),
            pending: 0,
            copy_complete: Some(true),
        };
        node.inner.on_beat("laptop", b).await;
        assert!(node.backend().remote());
    }
}
