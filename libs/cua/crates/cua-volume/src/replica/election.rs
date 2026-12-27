// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Who owns the volume: takeover when the owner is gone, hand-back when a
//! more reliable machine returns.

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::detector::Health;
use super::era::{EraRec, Pos};
use super::node::{Inner, State, save_eras};
use super::roles::{self, Role};
use super::wire::Msg;

impl Inner {
    /// A machine holding a copy takes the volume when its owner is down.
    pub(super) async fn maybe_takeover(self: &Arc<Self>) {
        struct Plan {
            epoch: u64,
            lineage: String,
            base: Pos,
            need: usize,
            owner: String,
        }
        let plan = {
            let mut st = self.st.lock().await;
            let owner = st.eras.owner().to_string();
            if owner == self.me {
                return;
            }
            if let Some(t) = st.last_takeover_try
                && t.elapsed() < self.cfg.takeover_cooldown
            {
                return;
            }
            let layout = self.layout_locked(&st);
            // A machine that keeps no copy never takes the volume, nor does
            // one whose copy is not whole: the files it lacks would be gone
            // for everyone.
            if layout.role_of(&self.me) != Role::Replica || !self.copy_complete(&st) {
                return;
            }
            let Some(op) = st.peers.get(&owner) else {
                return;
            };
            if !op.last_health.is_down() || !op.det.down_and_silent(Instant::now()) {
                return;
            }
            // A machine that does not need to order writes leaves a flaky
            // owner alone (its changes wait in the outbox); one that does,
            // or one whose owner announced it was leaving, or has been gone
            // a long time, takes over.
            let wanted = st.authority_wanted.is_some_and(|t| {
                t.elapsed() < self.cfg.timing.confirm * 8 + Duration::from_secs(5)
            });
            let gone_long = op
                .det
                .gone_for(Instant::now(), op.down_since, self.cfg.idle_takeover);
            if !(wanted || op.intentional || gone_long) {
                return;
            }
            // The best whole copy that is up takes it; the others wait.
            let my = self.my_facts();
            for r in &layout.replicas {
                if *r == self.me || *r == owner {
                    continue;
                }
                let able = st.peers.get(r).is_some_and(|p| {
                    p.last_health == Health::Alive && p.copy_complete == Some(true)
                });
                if !able {
                    continue;
                }
                let theirs = self.member_facts(&st, r);
                if (theirs.rank, std::cmp::Reverse(r)) > (my.rank, std::cmp::Reverse(&self.me)) {
                    return;
                }
            }
            let n = self.active_members(&st).len();
            let need = if n >= 3 { n / 2 + 1 } else { 1 };
            st.last_takeover_try = Some(Instant::now());
            Plan {
                epoch: st.eras.epoch() + 1,
                lineage: st.eras.lineage.clone(),
                base: st.log.tail(),
                need,
                owner,
            }
        };
        if plan.need > 1 {
            let peers: Vec<_> = {
                let st = self.st.lock().await;
                st.peers
                    .iter()
                    .filter(|(k, p)| **k != plan.owner && p.last_health == Health::Alive)
                    .map(|(k, _)| k.clone())
                    .collect()
            };
            let mut set = tokio::task::JoinSet::new();
            for p in peers {
                if let Some(l) = self.ctl_link(&p) {
                    let (epoch, base) = (plan.epoch, plan.base);
                    let to = self.cfg.call_timeout.min(Duration::from_secs(5));
                    set.spawn(async move {
                        matches!(
                            l.call(
                                Msg::Prepare {
                                    epoch,
                                    base,
                                    complete: true
                                },
                                &[],
                                to
                            )
                            .await,
                            Ok((Msg::Promise { ok: true, .. }, _))
                        )
                    });
                }
            }
            let mut yes = 1;
            while let Some(r) = set.join_next().await {
                if r.unwrap_or(false) {
                    yes += 1;
                }
            }
            if yes < plan.need {
                tracing::info!(
                    yes,
                    need = plan.need,
                    "replica: not enough machines agree to take over"
                );
                return;
            }
        }
        let recs = {
            let mut st = self.st.lock().await;
            // The votes were for the copy as it was: a full copy may have
            // begun meanwhile.
            if st.eras.epoch() >= plan.epoch
                || st.eras.owner() != plan.owner
                || st.eras.lineage != plan.lineage
                || st.log.tail() < plan.base
                || !self.copy_complete(&st)
            {
                return;
            }
            let base = st.log.tail();
            if !self.begin_era(&mut st, plan.epoch, base) {
                return;
            }
            st.takeovers += 1;
            tracing::info!(
                epoch = plan.epoch,
                "replica: this machine took over the volume"
            );
            st.eras
                .recs
                .iter()
                .rev()
                .take(4)
                .rev()
                .cloned()
                .collect::<Vec<_>>()
        };
        // A pull from the old owner that is still waiting for an answer holds
        // the gate, and the new owner's writes with it.
        if let Some(l) = self.data_link_now(&plan.owner) {
            l.close();
        }
        self.announce(recs).await;
        self.wake.notify_one();
    }

    /// This machine owns the volume from now on (state lock held). An era
    /// that is not on the disk would be forgotten by a restart, and its
    /// number used again: then it does not begin.
    fn begin_era(&self, st: &mut State, epoch: u64, base: Pos) -> bool {
        let mut eras = st.eras.clone();
        eras.adopt(EraRec {
            epoch,
            owner: self.me.clone(),
            base,
            at_ms: self.wall_ms(),
        });
        if let Err(e) = save_eras(&self.dir, &eras) {
            tracing::warn!(error = %e, "replica: could not take the volume");
            return false;
        }
        st.eras = eras;
        true
    }

    pub(super) async fn announce(self: &Arc<Self>, recs: Vec<EraRec>) {
        let links: Vec<_> = {
            let l = self.links.lock().expect("links");
            l.values().filter_map(|p| p.ctl.clone()).collect()
        };
        for l in links {
            let recs = recs.clone();
            let to = self.cfg.call_timeout.min(Duration::from_secs(5));
            tokio::spawn(async move {
                let _ = l.call(Msg::Era { recs }, &[], to).await;
            });
        }
    }

    /// A vote. The machines that agree make the takeover the only one; what
    /// this one knows also keeps the volume from a machine that lacks some
    /// of it.
    pub(super) async fn handle_prepare(
        &self,
        from: &str,
        epoch: u64,
        base: Pos,
        complete: bool,
    ) -> Msg {
        let mut st = self.st.lock().await;
        let no = |reason: &str| Msg::Promise {
            ok: false,
            reason: reason.into(),
        };
        if epoch <= st.eras.epoch() {
            return no("that epoch has passed");
        }
        let owner = st.eras.owner().to_string();
        if owner == from {
            return no("the candidate is the owner");
        }
        if !complete {
            return no("the candidate does not hold a whole copy");
        }
        if st
            .peers
            .get(from)
            .is_some_and(|p| p.other_lineage(&st.eras.lineage))
        {
            return no("the candidate belongs to another volume");
        }
        // A machine that should hold a copy and is still making it cannot
        // tell what the candidate lacks. (One that keeps no copy votes: with
        // the owner gone, a group of three has no other majority.)
        if self.layout_locked(&st).role_of(&self.me) == Role::Replica && !self.copy_complete(&st) {
            return no("this machine's own copy is not whole");
        }
        let tail = st.log.tail();
        if base < st.eras.divergence(tail).unwrap_or(tail) {
            return no("this machine knows newer changes than the candidate");
        }
        if owner != self.me
            && !st
                .peers
                .get(&owner)
                .is_some_and(|p| p.last_health.is_down() && p.det.down_and_silent(Instant::now()))
        {
            return no("the owner is up from here");
        }
        let now = Instant::now();
        for (k, p) in &st.peers {
            if k != from
                && let Some((e, until)) = p.promised
                && e >= epoch
                && until > now
            {
                return no("already promised another machine");
            }
        }
        let until = now + self.cfg.timing.confirm * 4;
        self.peer_state(&mut st, from).promised = Some((epoch, until));
        Msg::Promise {
            ok: true,
            reason: String::new(),
        }
    }

    pub(super) async fn handle_era(self: &Arc<Self>, _from: &str, recs: Vec<EraRec>) {
        let advanced = {
            let mut st = self.st.lock().await;
            let a = st.eras.adopt_from(&recs);
            if a {
                let _ = save_eras(&self.dir, &st.eras);
                self.refresh_roles(&mut st);
            }
            a
        };
        if advanced {
            let me = self.clone();
            tokio::spawn(async move { me.reconcile_eras().await });
            self.wake.notify_one();
        }
    }

    /// The owner gives the volume back to a clearly more reliable machine
    /// that has been up and caught up for a while.
    pub(super) async fn maybe_handoff(self: &Arc<Self>) {
        // Not in the middle of a write, whose record is not in the log yet;
        // the next tick looks again.
        let Ok(_gate) = self.gate.try_lock() else {
            return;
        };
        let mut st = self.st.lock().await;
        if st.eras.owner() != self.me {
            return;
        }
        if let Some(t) = st.last_takeover_try
            && t.elapsed() < self.cfg.takeover_cooldown
        {
            return;
        }
        let layout = self.layout_locked(&st);
        let target = layout.owner.clone();
        if target == self.me || target.is_empty() {
            return;
        }
        let mine = self.my_facts();
        let Some(p) = st.peers.get(&target) else {
            return;
        };
        let stable = p
            .alive_since
            .is_some_and(|t| t.elapsed() >= self.cfg.handback_after);
        let tail = st.log.tail();
        if p.last_health != Health::Alive
            || !stable
            // Changes of its own may wait: it orders them once it owns.
            || p.copy_complete != Some(true)
            || p.acked != tail
            || !roles::clearly_better(&p.facts, &mine)
        {
            return;
        }
        let Some(link) = self.ctl_link(&target) else {
            return;
        };
        let epoch = st.eras.epoch() + 1;
        st.last_takeover_try = Some(Instant::now());
        // Nothing is written while the offer is out (the gate is held), so
        // the base is exact.
        let r = link
            .call(
                Msg::Handoff {
                    epoch,
                    to: target.clone(),
                    base: tail,
                },
                &[],
                self.cfg.call_timeout.min(Duration::from_secs(5)),
            )
            .await;
        if !matches!(r, Ok((Msg::HandoffReply { ok: true, .. }, _))) {
            return;
        }
        st.eras.adopt(EraRec {
            epoch,
            owner: target.clone(),
            base: tail,
            at_ms: self.wall_ms(),
        });
        let _ = save_eras(&self.dir, &st.eras);
        st.handbacks += 1;
        tracing::info!(to = %target, epoch, "replica: the volume went back to a more reliable machine");
        let recs: Vec<EraRec> = st.eras.recs.iter().rev().take(4).rev().cloned().collect();
        drop(st);
        self.announce(recs).await;
        self.wake.notify_one();
    }

    pub(super) async fn handle_handoff(
        &self,
        from: &str,
        epoch: u64,
        to: String,
        base: Pos,
    ) -> Msg {
        let mut st = self.st.lock().await;
        let no = |reason: &str| Msg::HandoffReply {
            ok: false,
            reason: reason.into(),
        };
        if to != self.me {
            return no("not for this machine");
        }
        if from != st.eras.owner() || epoch != st.eras.epoch() + 1 {
            return no("the offer is stale");
        }
        if st.log.tail() != base || !self.copy_complete(&st) {
            return no("this machine is not caught up");
        }
        if !self.begin_era(&mut st, epoch, base) {
            return no("this machine cannot record that it owns the volume");
        }
        st.handbacks += 1;
        self.wake.notify_one();
        Msg::HandoffReply {
            ok: true,
            reason: String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::node::{Config, ReplicaNode};
    use super::super::oplog::{Op, Record};
    use super::super::roles::{Facts, Member};
    use super::super::simnet::SimNet;
    use super::*;
    use crate::fs::FsBackend;

    fn at(seq: u64) -> Pos {
        Pos { epoch: 1, seq }
    }

    /// `me`, one of three machines, holding a whole copy up to `at(5)` of the
    /// volume the studio owned until it went away.
    async fn follower(dir: &std::path::Path, me: &str) -> ReplicaNode {
        let members = [("studio", 9000), ("mini", 7000), ("laptop", 2000)]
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
        let (transport, _) = SimNet::new().join(me);
        let node = ReplicaNode::open(
            Config::fast(),
            me,
            me,
            dir,
            FsBackend::new(dir.join("data")),
            Arc::new(transport),
            members.clone(),
        )
        .await
        .unwrap();
        let mine = members.iter().find(|m| m.id == me).unwrap();
        node.set_facts(mine.facts.clone());
        let mut st = node.inner.st.lock().await;
        st.eras.recs[0].owner = "studio".into();
        for seq in 1..=5 {
            let op = Op::Delete {
                key: format!("k{seq}"),
                version: format!("v{seq}"),
                prev: None,
            };
            let pos = at(seq);
            st.log.append(Record { pos, op, at_ms: 0 }).unwrap();
        }
        node.inner.set_copy(&mut st, Some(at(5))).unwrap();
        for id in ["studio", "mini", "laptop"] {
            if id != me {
                node.inner.peer_state(&mut st, id).copy_complete = Some(true);
            }
        }
        let gone = Instant::now() - Duration::from_secs(60);
        let p = node.inner.peer_state(&mut st, "studio");
        p.det.bye(gone);
        p.last_health = Health::Away;
        p.down_since = Some(gone);
        p.intentional = true;
        drop(st);
        node
    }

    async fn vote(node: &ReplicaNode, from: &str, base: Pos, complete: bool) -> (bool, String) {
        match node.inner.handle_prepare(from, 2, base, complete).await {
            Msg::Promise { ok, reason } => (ok, reason),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_candidate_that_lacks_something_gets_no_vote() {
        let dir = tempfile::tempdir().unwrap();
        let mini = follower(dir.path(), "mini").await;
        let (ok, why) = vote(&mini, "laptop", at(9), false).await;
        assert!(!ok && why.contains("whole copy"), "{why}");
        let (ok, why) = vote(&mini, "laptop", at(4), true).await;
        assert!(!ok && why.contains("newer changes"), "{why}");
        // Its own copy is not whole: it cannot judge.
        mini.inner
            .set_copy(&mut *mini.inner.st.lock().await, None)
            .unwrap();
        let (ok, why) = vote(&mini, "laptop", at(5), true).await;
        assert!(!ok && why.contains("own copy"), "{why}");
        mini.inner
            .set_copy(&mut *mini.inner.st.lock().await, Some(at(5)))
            .unwrap();
        assert!(vote(&mini, "laptop", at(5), true).await.0);
    }

    /// Two copies are kept, so with the owner gone the third machine is the
    /// only other vote there is.
    #[tokio::test]
    async fn a_machine_that_keeps_no_copy_votes_for_a_whole_one() {
        let dir = tempfile::tempdir().unwrap();
        let laptop = follower(dir.path(), "laptop").await;
        laptop
            .inner
            .set_copy(&mut *laptop.inner.st.lock().await, None)
            .unwrap();
        assert!(!vote(&laptop, "mini", at(5), false).await.0);
        assert!(!vote(&laptop, "mini", at(4), true).await.0);
        assert!(vote(&laptop, "mini", at(5), true).await.0);
    }

    #[tokio::test]
    async fn a_copy_that_is_not_whole_is_not_given_the_volume() {
        let dir = tempfile::tempdir().unwrap();
        let mini = follower(dir.path(), "mini").await;
        let offer = async || {
            let to = "mini".to_string();
            match mini.inner.handle_handoff("studio", 2, to, at(5)).await {
                Msg::HandoffReply { ok, .. } => ok,
                other => panic!("{other:?}"),
            }
        };
        mini.inner
            .set_copy(&mut *mini.inner.st.lock().await, None)
            .unwrap();
        assert!(!offer().await);
        assert_eq!(mini.inner.st.lock().await.eras.owner(), "studio");
        mini.inner
            .set_copy(&mut *mini.inner.st.lock().await, Some(at(5)))
            .unwrap();
        assert!(offer().await);
        assert_eq!(mini.inner.st.lock().await.eras.owner(), "mini");
    }

    /// With two machines there is no vote: the machine itself has to know,
    /// also after a restart in the middle of its copy.
    #[tokio::test]
    async fn a_machine_whose_copy_is_not_whole_does_not_take_over() {
        for whole in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mini = follower(dir.path(), "mini").await;
            {
                let mut st = mini.inner.st.lock().await;
                st.members.remove("laptop");
                st.peers.remove("laptop");
                if !whole {
                    mini.inner.set_copy(&mut st, None).unwrap();
                }
                save_eras(&mini.inner.dir, &st.eras).unwrap();
            }
            mini.inner.maybe_takeover().await;
            assert_eq!(mini.is_owner().await, whole);
            drop(mini);
            let mini = super::super::copymark::CopyMark::load(&dir.path().join("replica"));
            assert_eq!(mini.unwrap().unwrap().complete.is_some(), whole);
        }
    }
}
