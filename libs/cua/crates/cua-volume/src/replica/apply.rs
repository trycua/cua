// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The replica side: apply the owner's records in order, catch up from a
//! snapshot, and put right a copy that was on the wrong side of a takeover.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use super::copymark::CopyMark;
use super::era::{Eras, Pos};
use super::link::Link;
use super::migrate::{self, Unlogged};
use super::node::{Inner, State, save_eras};
use super::oplog::{Op, Record};
use super::wire::{Cond, Hello, Msg, Pending, Rep, Req, Src};
use crate::backend::{Backend, ObjectMeta};
use crate::fs::ApplySource;
use crate::{Error, Result};

/// What a full copy does with a version only this machine shows.
enum Offer {
    /// It is in the outbox.
    Waits,
    /// The owner moved on from it; the version of its delete, if it did that.
    Known(Option<String>),
}

/// The `len` bytes at `at`, if `data` has them (both came from a peer).
pub(super) fn part_of(data: &[u8], at: u64, len: u64) -> Option<&[u8]> {
    let end = at.checked_add(len)?;
    data.get(usize::try_from(at).ok()?..usize::try_from(end).ok()?)
}

impl Inner {
    /// Where the bytes of `meta` can come from without the network, if
    /// anywhere on this machine.
    async fn local_source(&self, meta: &ObjectMeta) -> Option<ApplySource> {
        if meta.size == 0 {
            return Some(ApplySource::Bytes(vec![]));
        }
        if let Ok(Some(h)) = self.store.head(&meta.key).await
            && h.etag == meta.etag
            && let Ok(path) = self.store.version_file(&meta.key, &h.version)
            && path.is_file()
        {
            return Some(ApplySource::File { path, link: true });
        }
        let pending: Vec<Pending> = {
            let st = self.st.lock().await;
            st.outbox
                .items()
                .iter()
                .filter(|p| {
                    p.meta
                        .as_ref()
                        .is_some_and(|m| m.etag == meta.etag && m.size == meta.size)
                })
                .cloned()
                .collect()
        };
        for p in pending {
            let path = match &p.src {
                Src::Spool { key, version } => self.spool.version_file(key, version),
                Src::Data { key, version } => self.store.version_file(key, version),
            };
            if let Ok(path) = path
                && path.is_file()
            {
                return Some(ApplySource::File { path, link: true });
            }
        }
        None
    }

    /// The bytes of `meta`, from this machine if it has them, else pulled
    /// from `from_peer`.
    pub(super) async fn acquire(
        self: &Arc<Self>,
        from_peer: &str,
        meta: &ObjectMeta,
        inline: Option<Vec<u8>>,
    ) -> Result<ApplySource> {
        if let Some(b) = inline {
            return Ok(ApplySource::Bytes(b));
        }
        if let Some(s) = self.local_source(meta).await {
            return Ok(s);
        }
        let dl = self
            .data_link(from_peer)
            .await
            .ok_or_else(|| Error::Backend("no data link to the owner".into()))?;
        let seed = self.store.head(&meta.key).await.ok().flatten();
        let path = self
            .pull(
                &dl,
                Src::Data {
                    key: meta.key.clone(),
                    version: meta.version.clone(),
                },
                meta,
                seed.as_ref(),
            )
            .await?;
        Ok(ApplySource::File { path, link: false })
    }

    pub(super) async fn handle_append(
        self: &Arc<Self>,
        link: &Arc<Link>,
        epoch: u64,
        records: Vec<super::wire::RecordW>,
        data: Vec<u8>,
    ) -> Msg {
        let t0 = std::time::Instant::now();
        let _g = self.gate.lock().await;
        tracing::debug!(n = records.len(), gate_wait = ?t0.elapsed(), "replica: append received");
        {
            let mut st = self.st.lock().await;
            if link.peer != st.eras.owner() || epoch < st.eras.epoch() {
                st.fenced_writes += records.len() as u64;
                return Msg::Fenced {
                    eras: st.eras.recs.clone(),
                };
            }
            if epoch > st.eras.epoch() {
                return Msg::Behind {
                    applied: self.applied(&st),
                };
            }
        }
        if let Err(e) = self.settle_past().await {
            return Msg::Error {
                kind: e.tag().into(),
                message: e.to_string(),
            };
        }
        {
            // Still past the new era's base, with no records left to hand
            // over: only a full copy can tell which files the owner lacks.
            // A record applied over one of them would hide it.
            let st = self.st.lock().await;
            let tail = st.log.tail();
            if let Some(keep) = st.eras.divergence(tail) {
                return Msg::Behind { applied: keep };
            }
        }
        // Runs of small puts that came with their bytes are applied as one
        // batch (one disk barrier, one run of log records).
        let mut records = records.into_iter().peekable();
        while let Some(rw) = records.next() {
            if let (Op::Put { .. }, Some(_)) = (&rw.op, rw.body) {
                let mut run = vec![rw];
                while run.len() < 256
                    && records
                        .peek()
                        .is_some_and(|n| matches!(n.op, Op::Put { .. }) && n.body.is_some())
                {
                    run.push(records.next().expect("peeked"));
                }
                let tail = self.st.lock().await.log.tail();
                let mut expect = tail;
                let mut items = vec![];
                let mut recs = vec![];
                let mut gap = false;
                for r in run {
                    if r.pos <= tail {
                        continue;
                    }
                    let contiguous = if r.pos.epoch == expect.epoch {
                        r.pos.seq == expect.seq + 1
                    } else {
                        r.pos.epoch > expect.epoch && r.pos.seq == 1
                    };
                    if !contiguous {
                        gap = true;
                        break;
                    }
                    expect = r.pos;
                    let (o, l) = r.body.expect("a body");
                    let Some(bytes) = part_of(&data, o, l) else {
                        gap = true;
                        break;
                    };
                    if let Op::Put { meta, .. } = &r.op {
                        items.push((meta.clone(), bytes.to_vec()));
                    }
                    recs.push(Record {
                        pos: r.pos,
                        op: r.op,
                        at_ms: r.at_ms,
                    });
                }
                if !items.is_empty() {
                    if let Err(e) = self.store.apply_many(items).await {
                        if e.to_string().contains("No space")
                            || e.to_string().contains("disk is full")
                        {
                            self.st.lock().await.healthy = false;
                        }
                        return Msg::Error {
                            kind: e.tag().into(),
                            message: e.to_string(),
                        };
                    }
                    let last = recs.last().map(|r| r.pos);
                    let mut st = self.st.lock().await;
                    st.healthy = true;
                    if let Err(e) = st.log.append_batch(recs) {
                        return Msg::Error {
                            kind: e.tag().into(),
                            message: e.to_string(),
                        };
                    }
                    if let Some(p) = last {
                        self.applied_tx.send_replace(p);
                    }
                }
                if gap {
                    let t = self.st.lock().await.log.tail();
                    return Msg::Behind { applied: t };
                }
                continue;
            }
            let tail = self.st.lock().await.log.tail();
            if rw.pos <= tail {
                tracing::debug!(me = %self.me, pos = %rw.pos, %tail, key = %rw.op.key(), "replica: skipped (not after tail)");
                continue;
            }
            let contiguous = if rw.pos.epoch == tail.epoch {
                rw.pos.seq == tail.seq + 1
            } else {
                rw.pos.epoch > tail.epoch && rw.pos.seq == 1
            };
            if !contiguous {
                return Msg::Behind { applied: tail };
            }
            let inline = rw
                .body
                .and_then(|(o, l)| part_of(&data, o, l).map(<[u8]>::to_vec));
            let r: Result<()> = async {
                match &rw.op {
                    Op::Put { meta, .. } => {
                        let src = self.acquire(&link.peer, meta, inline).await?;
                        self.store.apply_put(meta.clone(), src).await?;
                    }
                    Op::Delete { key, version, .. } => {
                        self.store.apply_delete(key, version).await?;
                    }
                }
                Ok(())
            }
            .await;
            if let Err(e) = r {
                let full =
                    e.to_string().contains("disk is full") || e.to_string().contains("No space");
                if full {
                    self.st.lock().await.healthy = false;
                }
                return Msg::Error {
                    kind: e.tag().into(),
                    message: e.to_string(),
                };
            }
            let mut st = self.st.lock().await;
            st.healthy = true;
            tracing::debug!(me = %self.me, pos = %rw.pos, key = %rw.op.key(), "replica: applied");
            if let Err(e) = st.log.append(Record {
                pos: rw.pos,
                op: rw.op,
                at_ms: rw.at_ms,
            }) {
                return Msg::Error {
                    kind: e.tag().into(),
                    message: e.to_string(),
                };
            }
            self.applied_tx.send_replace(rw.pos);
        }
        let st = self.st.lock().await;
        Msg::Ack {
            applied: st.log.tail(),
        }
    }

    pub(super) async fn handle_snapshot(self: &Arc<Self>, link: &Arc<Link>, at: Pos) -> Msg {
        let _g = self.gate.lock().await;
        let epoch = {
            let mut st = self.st.lock().await;
            if link.peer != st.eras.owner() {
                st.fenced_writes += 1;
                return Msg::Fenced {
                    eras: st.eras.recs.clone(),
                };
            }
            if at.epoch > st.eras.epoch() {
                // The era comes first: only its base tells which records of
                // this machine the owner never saw. The copy would replace
                // what they did, and the log that says so.
                return Msg::Behind {
                    applied: self.applied(&st),
                };
            }
            st.eras.epoch()
        };
        let r = match self.settle_past().await {
            Ok(()) => {
                {
                    // A whole copy is never taken back to an earlier position:
                    // the owner's news of why it is there has yet to come.
                    let st = self.st.lock().await;
                    let tail = st.log.tail();
                    if self.copy_complete(&st) && at < tail && st.eras.divergence(tail).is_none() {
                        return Msg::Behind { applied: tail };
                    }
                }
                self.pull_snapshot(link, at, epoch).await
            }
            Err(e) => Err(e),
        };
        match r {
            Ok(()) => Msg::Ack { applied: at },
            Err(e) => Msg::Error {
                kind: e.tag().into(),
                message: e.to_string(),
            },
        }
    }

    /// Compares every file with the owner's and takes the owner's version of
    /// each that differs (gate held). A version of this machine that the
    /// owner has never seen goes to the owner as a change, so that it ends up
    /// in the volume (as a conflict copy when both have the file). `epoch` is
    /// the era this machine had settled its own records in: one that begins
    /// meanwhile may leave more of them behind.
    async fn pull_snapshot(self: &Arc<Self>, link: &Arc<Link>, at: Pos, epoch: u64) -> Result<()> {
        let peer = link.peer.clone();
        // From here on the files are a mix, whatever interrupts this.
        let lineage = {
            let mut st = self.st.lock().await;
            self.set_copy(&mut st, None)?;
            st.eras.lineage.clone()
        };
        let dl = self
            .data_link(&peer)
            .await
            .ok_or_else(|| Error::Backend("no data link to the owner".into()))?;
        let mut seen: HashSet<String> = HashSet::new();
        let mut after = String::new();
        loop {
            let req = Req::Heads {
                after_key: after.clone(),
                max: 512,
            };
            let (items, done) = match self.ask_owner(&dl, req).await? {
                Rep::Heads { items, done, .. } => (items, done),
                _ => return Err(Error::Backend("unexpected reply".into())),
            };
            for meta in &items {
                seen.insert(meta.key.clone());
                let local = self.store.head(&meta.key).await?;
                if local.as_ref().is_some_and(|l| l.version == meta.version) {
                    continue;
                }
                // A change made here to the very version the owner still has
                // stays visible until the owner takes it.
                let follows = {
                    let st = self.st.lock().await;
                    let first = st.outbox.items().iter().find(|p| p.key == meta.key);
                    first.is_some_and(|p| p.base.as_ref() == Some(&meta.version))
                };
                if follows {
                    continue;
                }
                if let Some(l) = local.filter(|l| l.etag != meta.etag) {
                    self.offer_unseen(&dl, l, true).await?;
                }
                let src = self.acquire(&peer, meta, None).await?;
                self.store.apply_put(meta.clone(), src).await?;
            }
            if let Some(last) = items.last() {
                after = last.key.clone();
            }
            if done || items.is_empty() {
                break;
            }
        }
        // Files the owner does not have: it deleted them, or never had them.
        for local in self.store.list("").await? {
            if seen.contains(&local.key) || self.st.lock().await.outbox.has_key(&local.key) {
                continue;
            }
            match self.offer_unseen(&dl, local.clone(), false).await? {
                Offer::Waits => {}
                Offer::Known(Some(marker)) => self.store.apply_delete(&local.key, &marker).await?,
                Offer::Known(None) => self.store.set_head(&local.key, None).await?,
            }
        }
        let mut st = self.st.lock().await;
        if st.eras.lineage != lineage || st.eras.owner() != peer || st.eras.epoch() != epoch {
            return Err(Error::Backend(
                "the volume moved during a full copy; it starts again".into(),
            ));
        }
        st.log.reset_to(at)?;
        self.set_copy(&mut st, Some(at))?;
        drop(st);
        self.applied_tx.send_replace(at);
        Ok(())
    }

    /// One request to the owner over its data link.
    async fn ask_owner(&self, dl: &Arc<Link>, req: Req) -> Result<Rep> {
        match dl.call(Msg::Req(req), &[], self.cfg.data_timeout).await {
            Ok((Msg::Rep(Rep::Fail { kind, message }), _)) => Err(Rep::into_error(&kind, message)),
            Ok((Msg::Rep(r), _)) => Ok(r),
            Ok(_) => Err(Error::Backend("unexpected reply".into())),
            Err(e) => Err(Error::Backend(e.to_string())),
        }
    }

    /// Queues `local`, a head of this machine, for the owner unless it already
    /// waits or the owner has moved on from it: it knows that version, and
    /// has another one (`owner_has`) or a delete in its place. A version it
    /// merely holds, with neither, is a head it lost.
    async fn offer_unseen(
        &self,
        dl: &Arc<Link>,
        local: ObjectMeta,
        owner_has: bool,
    ) -> Result<Offer> {
        // A presence record is only ever its newest version, and is written
        // again within the minute.
        if local.key.starts_with(crate::feed::DEVICES_PREFIX) {
            return Ok(Offer::Known(None));
        }
        {
            let st = self.st.lock().await;
            let waits = |p: &Pending| {
                p.key == local.key && p.meta.as_ref().is_some_and(|m| m.version == local.version)
            };
            if st.outbox.items().iter().any(waits) {
                return Ok(Offer::Waits);
            }
        }
        let req = Req::Versions {
            key: local.key.clone(),
        };
        // Newest first.
        let versions = match self.ask_owner(dl, req).await {
            Ok(Rep::Versions { items }) => items,
            Ok(_) => return Err(Error::Backend("unexpected reply".into())),
            Err(Error::NotFound(_)) => vec![],
            Err(e) => return Err(e),
        };
        if versions.iter().any(|v| v.version == local.version) {
            let marker = versions.into_iter().next().filter(|v| v.deleted);
            if owner_has || marker.is_some() {
                return Ok(Offer::Known(marker.map(|v| v.version)));
            }
        }
        tracing::info!(key = %local.key, "replica: the owner has never seen this machine's version; handing it over");
        let op = Op::Put {
            meta: local,
            prev: None,
        };
        let mut st = self.st.lock().await;
        self.queue_for_owner(&mut st, &op)?;
        Ok(Offer::Waits)
    }

    /// The owner answered `op` without making it the head of its key (it
    /// kept its own version, and stored this one as a conflict copy or had
    /// the same content). If the key still shows `op` here, nothing in the
    /// log will ever replace it: take the owner's version now.
    pub(super) async fn take_owners_version(
        self: &Arc<Self>,
        owner: &str,
        op: &Pending,
    ) -> Result<()> {
        let _g = self.gate.lock().await;
        {
            let st = self.st.lock().await;
            if st.eras.owner() != owner {
                return Err(Error::Backend("the volume has another owner now".into()));
            }
            // A later change to the key still waits, and settles it.
            let later = |p: &Pending| p.key == op.key && p.id != op.id;
            if st.outbox.items().iter().any(later) {
                return Ok(());
            }
        }
        let local = self.store.head(&op.key).await?;
        let ours = match (&op.meta, &local) {
            (Some(m), Some(l)) => m.version == l.version,
            (None, None) => true,
            _ => false,
        };
        if !ours {
            // The log or a full copy replaced it already.
            return Ok(());
        }
        if self.is_client.load(std::sync::atomic::Ordering::SeqCst) {
            // It reads through the machines that hold a copy. Its own is out
            // of date from here on.
            if local.is_some() {
                let mut st = self.st.lock().await;
                self.set_copy(&mut st, None)?;
                drop(st);
                self.store.set_head(&op.key, None).await?;
            }
            return Ok(());
        }
        let dl = self
            .data_link(owner)
            .await
            .ok_or_else(|| Error::Backend("no data link to the owner".into()))?;
        let req = Req::Head {
            key: op.key.clone(),
        };
        match self.ask_owner(&dl, req).await? {
            Rep::Head { meta: Some(meta) } => {
                let src = self.acquire(owner, &meta, None).await?;
                self.store.apply_put(meta, src).await?;
            }
            // Deleted since.
            Rep::Head { meta: None } => self.store.set_head(&op.key, None).await?,
            _ => return Err(Error::Backend("unexpected reply".into())),
        }
        Ok(())
    }

    /// This machine holds records past a later era's base (it was the owner
    /// while another took over, or it was ahead): move those heads back,
    /// keep every version, and queue the changes for the new owner.
    pub(super) async fn reconcile_eras(self: &Arc<Self>) {
        let _g = self.gate.lock().await;
        if let Err(e) = self.settle_past().await {
            tracing::warn!(error = %e, "replica: could not hand over this machine's divergent changes yet");
        }
    }

    /// Puts right what this machine did before now (gate held): a write cut
    /// short, then the records a later era left behind. Whatever adds to the
    /// log or replaces it calls this first: a record past the divergent tail
    /// would hide it for good.
    pub(super) async fn settle_past(&self) -> Result<()> {
        self.drop_stale_log(&mut *self.st.lock().await)?;
        self.recover_intent_gated().await?;
        self.reconcile_locked().await
    }

    /// Puts the head of `op`'s key back to what it was before `op`, unless
    /// something else changed it since (gate held).
    pub(super) async fn rewind(&self, op: &Op) -> Result<()> {
        let head = self.store.head(op.key()).await?;
        let ours = match op {
            Op::Put { meta, .. } => head.is_some_and(|h| h.version == meta.version),
            Op::Delete { .. } => head.is_none(),
        };
        if !ours {
            return Ok(());
        }
        match self.store.set_head(op.key(), op.prev().cloned()).await {
            // A presence record keeps only its newest version: there is
            // nothing to go back to.
            Err(Error::NotFound(_)) => self.store.set_head(op.key(), None).await,
            r => r,
        }
    }

    /// Puts `op` in the outbox as a change against what its key was before,
    /// unless it already waits there (state lock held).
    pub(super) fn queue_for_owner(&self, st: &mut State, op: &Op) -> Result<()> {
        let key = op.key().to_string();
        let meta = match op {
            Op::Put { meta, .. } => Some(meta.clone()),
            Op::Delete { .. } => None,
        };
        let base = op.prev().map(|p| p.version.clone());
        let src = Src::Data {
            key: key.clone(),
            version: meta.as_ref().map(|m| m.version.clone()).unwrap_or_default(),
        };
        if st
            .outbox
            .items()
            .iter()
            .any(|p| p.key == key && p.src == src && p.base == base)
        {
            return Ok(());
        }
        st.outbox.add(Pending {
            id: crate::new_id(),
            key,
            meta,
            base,
            cond: Cond::None,
            machine: self.me.clone(),
            name: self.name.clone(),
            ts_ms: self.wall_ms(),
            src,
            body: None,
            overwrite: false,
        })
    }

    /// [`Inner::reconcile_eras`] with the gate held. The records leave the
    /// log last: a crash or an error before that finds them there again, and
    /// every step can be repeated.
    pub(super) async fn reconcile_locked(&self) -> Result<()> {
        // Again after each cut: a later era may have come meanwhile, with an
        // earlier base.
        loop {
            let (keep, tail_records) = {
                let mut st = self.st.lock().await;
                let tail = st.log.tail();
                let Some(keep) = st.eras.divergence(tail) else {
                    return Ok(());
                };
                let recs = st.log.range(keep, tail);
                tracing::info!(%keep, n = recs.len(), "replica: this machine was ahead of the new owner; handing over its tail");
                // Oldest first: they go to the new owner as changes against
                // what each key was before.
                for rec in &recs {
                    self.queue_for_owner(&mut st, &rec.op)?;
                }
                (keep, recs)
            };
            // Newest first: rewind each head to what it was before.
            for rec in tail_records.iter().rev() {
                self.rewind(&rec.op).await?;
            }
            let mut st = self.st.lock().await;
            st.log.cut_after(keep)?;
            let tail = st.log.tail();
            for p in st.peers.values_mut() {
                if p.acked > tail {
                    p.acked = tail;
                }
            }
            if tail_records.is_empty() {
                // The log does not reach back to `keep` (it began with the
                // files already there, or was trimmed): no records say what
                // to hand over. The tail stays where it is, and a full copy
                // compares the files instead.
                if st.eras.owner() != self.me {
                    self.set_copy(&mut st, None)?;
                }
                return Ok(());
            }
        }
    }

    /// Two volumes that started apart met; this machine is the less
    /// reliable one and joins the other's: everything it has goes to the new
    /// owner as changes against nothing (identical files merge, different
    /// ones become conflict copies).
    pub(super) async fn join_lineage(self: &Arc<Self>, h: Hello) {
        if h.lineage.is_empty() || h.eras.is_empty() {
            // Nothing says who owns it.
            tracing::warn!(other = %h.machine, "replica: the other machine's volume has no history; not joining it");
            return;
        }
        let _g = self.gate.lock().await;
        // The log starts over below.
        if let Err(e) = self.recover_intent_gated().await {
            tracing::warn!(error = %e, "replica: could not join another machine's volume yet");
            return;
        }
        let mut st = self.st.lock().await;
        if st.eras.lineage == h.lineage {
            return;
        }
        tracing::info!(other = %h.machine, "replica: joining another machine's volume");
        let heads = match self.store.list("").await {
            Ok(h) => h,
            Err(_) => return,
        };
        for meta in heads {
            if st.outbox.has_key(&meta.key) {
                continue;
            }
            let queued = st.outbox.add(Pending {
                id: crate::new_id(),
                key: meta.key.clone(),
                meta: Some(meta.clone()),
                base: None,
                cond: Cond::None,
                machine: self.me.clone(),
                name: self.name.clone(),
                ts_ms: self.wall_ms(),
                src: Src::Data {
                    key: meta.key.clone(),
                    version: meta.version.clone(),
                },
                body: None,
                overwrite: false,
            });
            if let Err(e) = queued {
                tracing::warn!(error = %e, "replica: could not join another machine's volume yet");
                return;
            }
        }
        // What this machine holds is a copy of nothing the other volume
        // knows: it needs a full one. The mark goes before the volume it is
        // about, and names it, so that no crash leaves a whole one.
        let eras = Eras {
            lineage: h.lineage.clone(),
            recs: h.eras.clone(),
        };
        let mark = CopyMark {
            stale_log: true,
            ..CopyMark::incomplete(&eras.lineage)
        };
        let saved = mark
            .save(&self.dir)
            .and_then(|()| save_eras(&self.dir, &eras));
        if let Err(e) = saved {
            tracing::warn!(error = %e, "replica: could not join another machine's volume yet");
            return;
        }
        st.copy = mark;
        st.eras = eras;
        if let Err(e) = self.drop_stale_log(&mut st) {
            tracing::warn!(error = %e, "replica: the log of the volume left behind stays until it can be replaced");
        }
        self.applied_tx.send_replace(Pos::ZERO);
        for p in st.peers.values_mut() {
            p.acked = Pos::ZERO;
            p.answered = Pos::ZERO;
            p.missed_acks = 0;
            p.ack_rtt_ms = None;
            // Said of the volume left behind.
            p.copy_complete = None;
        }
        self.refresh_roles(&mut st);
    }

    #[allow(dead_code)]
    pub(super) fn incoming_dir(&self) -> PathBuf {
        self.dir.join("incoming")
    }
}

impl Inner {
    /// Changes made to the store while replication was not looking (an older
    /// build on the same home) go into the log (this machine owns the
    /// Volume) or to the owner as changes (it does not).
    pub(super) async fn adopt_unlogged(&self) -> Result<()> {
        let unlogged = {
            let st = self.st.lock().await;
            migrate::find_unlogged(&self.dir, &self.store, &st.log).await?
        };
        if unlogged.is_empty() {
            return Ok(());
        }
        tracing::info!(
            n = unlogged.len(),
            "replica: found changes made while replication was off; handing them over"
        );
        let mut st = self.st.lock().await;
        let owner = st.eras.owner() == self.me;
        if owner {
            self.finish_restart(&mut st)?;
        }
        for u in unlogged {
            if owner {
                let op = match u {
                    Unlogged::Put { meta, prev } => super::oplog::Op::Put { meta, prev },
                    Unlogged::Delete { key, version, prev } => {
                        super::oplog::Op::Delete { key, version, prev }
                    }
                };
                self.commit_locked(&mut st, op)?;
            } else {
                let (key, meta, base, src) = match u {
                    Unlogged::Put { meta, prev } => {
                        let src = Src::Data {
                            key: meta.key.clone(),
                            version: meta.version.clone(),
                        };
                        (meta.key.clone(), Some(meta), prev.map(|p| p.version), src)
                    }
                    Unlogged::Delete { key, prev, .. } => {
                        let src = Src::Data {
                            key: key.clone(),
                            version: String::new(),
                        };
                        (key, None, prev.map(|p| p.version), src)
                    }
                };
                st.outbox.add(Pending {
                    id: crate::new_id(),
                    key,
                    meta,
                    base,
                    cond: Cond::None,
                    machine: self.me.clone(),
                    name: self.name.clone(),
                    ts_ms: self.wall_ms(),
                    src,
                    body: None,
                    overwrite: false,
                })?;
            }
        }
        Ok(())
    }

    /// Records what the heads are now (see [`migrate`]).
    pub(super) async fn save_snapshot(&self) {
        let pos = self.st.lock().await.log.tail();
        if let Err(e) = migrate::save_snap(&self.dir, &self.store, pos).await {
            tracing::warn!(error = %e, "replica: could not save the heads snapshot");
        }
    }
}
