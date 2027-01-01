// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Writes: at the owner (serialized, logged, shipped), forwarded from other
//! machines, and saved for later when the owner is away.
//!
//! A write at the owner holds `Inner::gate` from the first look at a key's
//! head until the log knows the new one. The state lock is taken only to
//! look and to log, never across the store's disk work: heartbeats, health
//! and status need it, and a machine that cannot answer them looks dead.
//! The order is `gate`, then `st`; nothing takes `gate` while holding `st`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::apply::part_of;
use super::era::Pos;
use super::link::{CallError, Link};
use super::merge::{self, Resolution};
use super::node::{Inner, State, write_synced};
use super::oplog::{Op, Record};
use super::status::Durability;
use super::wire::{Chan, Cond, MAX_CONTENT, Msg, Outcome, Pending, Rep, Req, Src};
use crate::backend::{Backend, Condition, ObjectMeta};
use crate::fs::{ApplySource, FsBackend, Temp, check_content};
use crate::{Error, Result};

/// What the owner says when asked to write and it is not the owner (the
/// caller looks up the new owner and retries).
pub(super) const NOT_OWNER: &str = "this machine does not keep the volume now";

pub(super) fn is_not_owner(e: &Error) -> bool {
    matches!(e, Error::Backend(m) if m == NOT_OWNER)
}

/// The bytes of a write.
pub(super) enum Body {
    Bytes(Vec<u8>),
    File(PathBuf),
}

impl Body {
    pub fn size(&self) -> u64 {
        match self {
            Body::Bytes(b) => b.len() as u64,
            Body::File(p) => std::fs::metadata(p).map_or(0, |m| m.len()),
        }
    }
}

/// Why a forward did not happen.
pub(super) enum Fwd {
    /// No answer from the owner.
    Unreachable(String),
    /// The owner answered with an error.
    Remote(Error),
}

fn unreachable_msg(owner: &str) -> String {
    format!("{owner}, which keeps this volume in order, cannot be reached right now")
}

/// What a write was about to do, kept on disk until the log knows of it.
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Intent {
    keys: Vec<(String, bool)>,
    /// The era it was written in (zero: recorded by an older build).
    #[serde(default)]
    epoch: u64,
    /// The head of each key before the write.
    #[serde(default)]
    prev: Vec<Option<ObjectMeta>>,
}

/// The right to change heads and the log as the owner. While it is held
/// nothing else applies, rewinds or writes; the era may still move.
struct Turn<'a> {
    _gate: tokio::sync::MutexGuard<'a, ()>,
    epoch: u64,
}

/// What became of a write whose bytes reached the store.
enum Wrote {
    Logged(ObjectMeta, Pos),
    /// Another machine took the volume meanwhile. The head was put back;
    /// the bytes are still there under this version.
    Moved(ObjectMeta),
}

impl Inner {
    fn intent_path(&self) -> PathBuf {
        self.dir.join("intent.json")
    }

    /// Whole and on the disk before the store changes, so that a crash never
    /// leaves half of it (gate held: one writer, one temporary name).
    fn write_intent(&self, turn: &Turn<'_>, i: Intent) -> Result<()> {
        let i = Intent {
            epoch: turn.epoch,
            ..i
        };
        write_synced(&self.intent_path(), &serde_json::to_vec(&i)?)
    }

    fn clear_intent(&self) {
        let _ = std::fs::remove_file(self.intent_path());
    }

    /// Whether this machine orders writes now, with nothing in its log that
    /// a later era left behind, and no log still to be started over.
    fn orders_writes(&self, st: &State) -> bool {
        st.eras.owner() == self.me
            && st.eras.divergence(st.log.tail()).is_none()
            && !st.copy.lost_log
    }

    /// Whether `turn` may still log what it wrote: this machine orders
    /// writes, in the era the turn began in. An era that moved away and came
    /// back is another one: its owner in between may have granted the same
    /// conditional write.
    fn holds(&self, st: &State, turn: &Turn<'_>) -> bool {
        st.eras.epoch() == turn.epoch && self.orders_writes(st)
    }

    /// Waits for this machine's turn to write; `None` when it is not the
    /// owner. Fails while an earlier write could not be put right: a new one
    /// would replace its intent.
    async fn begin_write(&self) -> Result<Option<Turn<'_>>> {
        // Looked at first without the gate, which a replica may hold for as
        // long as it pulls a large file.
        if self.st.lock().await.eras.owner() != self.me {
            return Ok(None);
        }
        let gate = self.gate.lock().await;
        // A write that reached the store and could not be logged (the disk
        // was full) is logged before the next one replaces its intent.
        // A machine that lost the volume and took it back may still hold a
        // tail another owner did not see. New records must not cover it.
        self.settle_past().await?;
        let mut st = self.st.lock().await;
        self.finish_restart(&mut st)?;
        Ok(self.orders_writes(&st).then(|| Turn {
            _gate: gate,
            epoch: st.eras.epoch(),
        }))
    }

    /// A crash between the store write and the log append leaves a head
    /// the log does not know. Make it known. A crash after that may leave a
    /// divergent tail with no intent: it is handed over too.
    pub(super) async fn recover_intent(&self) -> Result<()> {
        let _g = self.gate.lock().await;
        self.settle_past().await
    }

    /// [`Inner::recover_intent`] with the gate held. Whatever moves the log's
    /// tail calls it first: past that, what the write did can no longer be
    /// told from what came after. The intent goes only once its write is in
    /// the log or in the outbox.
    pub(super) async fn recover_intent_gated(&self) -> Result<()> {
        let path = self.intent_path();
        let b = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        if b.is_empty() {
            // An older build, which did not sync it, lost power.
            tracing::warn!("replica: the record of an unfinished write is empty");
            self.clear_intent();
            return Ok(());
        }
        let i: Intent = serde_json::from_slice(&b).map_err(|e| {
            Error::Backend(format!(
                "the record of an unfinished write ({}) cannot be read: {e}",
                path.display()
            ))
        })?;
        let mut last: HashMap<String, Op> = HashMap::new();
        let (whole_log, saved) = {
            let wanted: HashSet<&str> = i.keys.iter().map(|(k, _)| k.as_str()).collect();
            let st = self.st.lock().await;
            for r in st.log.range(Pos::ZERO, st.log.tail()) {
                if wanted.contains(r.op.key()) {
                    last.insert(r.op.key().to_string(), r.op);
                }
            }
            // Heads shown here while they wait in the outbox are not this
            // write's.
            let saved: HashSet<String> = st
                .outbox
                .items()
                .iter()
                .filter(|p| matches!(p.src, Src::Spool { .. }))
                .filter_map(|p| p.meta.as_ref().map(|m| m.version.clone()))
                .collect();
            (st.log.after(Pos::ZERO, 0).is_some(), saved)
        };
        let mut ops = vec![];
        // Writes of an older build whose key the log says nothing about any
        // more: the head may be theirs or an older one.
        let mut unsure = vec![];
        for (n, (key, deleted)) in i.keys.iter().enumerate() {
            // An older build did not record the head before the write; the
            // log knows it, unless it was trimmed.
            let prev = match (i.prev.get(n), last.get(key)) {
                (Some(prev), _) => Some(prev.clone()),
                (None, Some(Op::Put { meta, .. })) => Some(Some(meta.clone())),
                (None, Some(Op::Delete { .. })) => Some(None),
                (None, None) => whole_log.then_some(None),
            };
            let op = match (deleted, self.store.head(key).await?) {
                (false, Some(h)) => {
                    let logged = matches!(last.get(key), Some(Op::Put { meta, .. }) if meta.version == h.version);
                    let untouched = prev
                        .as_ref()
                        .and_then(Option::as_ref)
                        .is_some_and(|p| p.version == h.version);
                    if logged || untouched || saved.contains(&h.version) {
                        continue;
                    }
                    Op::Put {
                        meta: h,
                        prev: prev.clone().flatten(),
                    }
                }
                (true, None) => {
                    if matches!(last.get(key), Some(Op::Delete { .. })) {
                        continue;
                    }
                    let Ok(vs) = self.store.versions(key).await else {
                        continue;
                    };
                    let Some(v) = vs.into_iter().find(|v| v.deleted) else {
                        continue;
                    };
                    Op::Delete {
                        key: key.clone(),
                        version: v.version,
                        prev: prev.clone().flatten(),
                    }
                }
                _ => continue,
            };
            if prev.is_some() {
                ops.push(op);
            } else {
                unsure.push(self.with_older_version(op).await);
            }
        }
        if !ops.is_empty() || !unsure.is_empty() {
            let mut st = self.st.lock().await;
            if st.eras.divergence(st.log.tail()).is_none() {
                self.finish_restart(&mut st)?;
            }
            let tail = st.log.tail();
            if self.orders_writes(&st) {
                let epoch = st.eras.epoch();
                ops.append(&mut unsure);
                self.commit_batch(&mut st, epoch, ops)?;
            } else {
                // Another machine took the volume during the write, so the
                // change goes to the new owner.
                for op in &unsure {
                    self.queue_for_owner(&mut st, op)?;
                }
                if (i.epoch > 0 && i.epoch >= tail.epoch) || st.eras.divergence(tail).is_some() {
                    // It is past what the new owner had: it joins the
                    // divergent tail, handed over below.
                    self.commit_batch(&mut st, i.epoch.max(tail.epoch), ops)?;
                } else {
                    // The log already holds a later owner's records, or
                    // nobody recorded the era. Queued before the heads move,
                    // so that a crash here queues it again rather than
                    // losing it.
                    for op in &ops {
                        self.queue_for_owner(&mut st, op)?;
                    }
                    drop(st);
                    for op in ops.iter().rev() {
                        self.rewind(op).await?;
                    }
                }
            }
        }
        self.clear_intent();
        self.reconcile_locked().await
    }

    /// `op` with the version its key had before it as `prev`, as far as the
    /// store can tell.
    async fn with_older_version(&self, mut op: Op) -> Op {
        let ((key, version), prev) = match &mut op {
            Op::Put { meta, prev } => ((&meta.key, &meta.version), prev),
            Op::Delete { key, version, prev } => ((&*key, &*version), prev),
        };
        if let Ok(vs) = self.store.versions(key).await
            && let Some(v) = vs.into_iter().find(|v| v.version < *version)
            && !v.deleted
            && let Ok((_, meta)) = self.store.get(key, Some(&v.version)).await
        {
            *prev = Some(meta);
        }
        op
    }

    /// Appends `op` to the log at the next position (state lock held).
    pub(super) fn commit_locked(&self, st: &mut State, op: Op) -> Result<Pos> {
        let epoch = st.eras.epoch();
        self.commit_batch(st, epoch, vec![op])
    }

    /// Appends `ops` to the log in `epoch` with one disk barrier (state lock
    /// held). Returns the last position.
    fn commit_batch(&self, st: &mut State, epoch: u64, ops: Vec<Op>) -> Result<Pos> {
        let tail = st.log.tail();
        let mut pos = Pos {
            epoch,
            seq: if tail.epoch == epoch { tail.seq } else { 0 },
        };
        let at_ms = self.wall_ms();
        let recs = ops
            .into_iter()
            .map(|op| {
                pos.seq += 1;
                Record { pos, op, at_ms }
            })
            .collect();
        st.log.append_batch(recs)?;
        self.applied_tx.send_replace(pos);
        Ok(pos)
    }

    /// Logs what the turn wrote to the store. When the era moved while the
    /// disk was busy, even if it came back since, this turn no longer orders
    /// these writes: their heads go back to what they were, and `None` says
    /// to ask the owner of now.
    async fn settle(&self, turn: &Turn<'_>, ops: Vec<Op>) -> Result<Option<Pos>> {
        {
            let mut st = self.st.lock().await;
            if self.holds(&st, turn) {
                let pos = self.commit_batch(&mut st, turn.epoch, ops)?;
                drop(st);
                self.clear_intent();
                self.wake.notify_one();
                return Ok(Some(pos));
            }
        }
        tracing::info!(
            n = ops.len(),
            "replica: the volume moved during a write; taking it to the new owner"
        );
        for op in ops.iter().rev() {
            self.rewind(op).await?;
        }
        self.clear_intent();
        Ok(None)
    }

    /// A write at the owner.
    pub(super) async fn owner_put(
        &self,
        key: &str,
        body: Body,
        cond: Condition,
    ) -> Result<(ObjectMeta, Pos)> {
        match self.owner_put_try(key, body, cond).await {
            Ok(r) => r,
            Err(_) => Err(Error::Backend(NOT_OWNER.into())),
        }
    }

    /// A write at the owner; hands the body back when this machine is not
    /// the owner (any more).
    pub(super) async fn owner_put_try(
        &self,
        key: &str,
        body: Body,
        cond: Condition,
    ) -> std::result::Result<Result<(ObjectMeta, Pos)>, Body> {
        let turn = match self.begin_write().await {
            Ok(Some(turn)) => turn,
            Ok(None) => return Err(body),
            Err(e) => return Ok(Err(e)),
        };
        match self.put_in_turn(&turn, key, body, cond).await {
            Ok(Wrote::Logged(meta, pos)) => Ok(Ok((meta, pos))),
            Ok(Wrote::Moved(meta)) => match self.store.version_file(key, &meta.version) {
                Ok(path) => Err(Body::File(path)),
                Err(e) => Ok(Err(e)),
            },
            Err(e) => Ok(Err(e)),
        }
    }

    async fn put_in_turn(
        &self,
        turn: &Turn<'_>,
        key: &str,
        body: Body,
        cond: Condition,
    ) -> Result<Wrote> {
        let prev = self.store.head(key).await?;
        self.write_intent(
            turn,
            Intent {
                keys: vec![(key.to_string(), false)],
                prev: vec![prev.clone()],
                ..Default::default()
            },
        )?;
        let meta = match body {
            Body::Bytes(b) => self.store.put(key, b, cond).await,
            Body::File(p) => self.store.put_file(key, &p, cond).await,
        };
        let meta = match meta {
            Ok(m) => m,
            Err(e) => {
                self.clear_intent();
                return Err(e);
            }
        };
        let op = Op::Put {
            meta: meta.clone(),
            prev,
        };
        Ok(match self.settle(turn, vec![op]).await? {
            Some(pos) => Wrote::Logged(meta, pos),
            None => Wrote::Moved(meta),
        })
    }

    pub(super) async fn owner_delete(&self, key: &str, cond: Condition) -> Result<Pos> {
        match self.begin_write().await? {
            Some(turn) => self.delete_in_turn(&turn, key, cond).await,
            None => Err(Error::Backend(NOT_OWNER.into())),
        }
    }

    async fn delete_in_turn(&self, turn: &Turn<'_>, key: &str, cond: Condition) -> Result<Pos> {
        let prev = self.store.head(key).await?;
        self.write_intent(
            turn,
            Intent {
                keys: vec![(key.to_string(), true)],
                prev: vec![prev.clone()],
                ..Default::default()
            },
        )?;
        let version = match self.store.delete_versioned(key, cond).await {
            Ok(v) => v,
            Err(e) => {
                self.clear_intent();
                return Err(e);
            }
        };
        let op = Op::Delete {
            key: key.to_string(),
            version,
            prev,
        };
        self.settle(turn, vec![op])
            .await?
            .ok_or_else(|| Error::Backend(NOT_OWNER.into()))
    }

    /// Copies holding `pos`, copies wanted, and copies that could still
    /// hold it (machines holding it, plus holders that are up and have not
    /// acknowledged yet) (state lock held). A holder whose link is down at
    /// this instant still counts while it is believed up: a link that drops
    /// and is redialed within a beat is not a machine that went away, and
    /// the failure detector (or a goodbye) says when one has. A machine still
    /// making its copy, or settling changes of its own, is not one, and is
    /// not waited for.
    fn copies_at(&self, st: &State, pos: Pos) -> (usize, usize, usize) {
        let layout = self.layout_locked(st);
        let want = layout.replicas.len().max(1);
        let mut copies = 1;
        let mut possible = 1;
        for r in &layout.replicas {
            if *r == self.me {
                continue;
            }
            if let Some(p) = st.peers.get(r)
                && !p.last_health.is_down()
            {
                if self.peer_holds(st, p, p.acked, pos) {
                    copies += 1;
                    possible += 1;
                } else if !st.copy.lost_log
                    && p.settled()
                    && p.missed_acks < 2
                    && p.ack_rtt_ms
                        .is_none_or(|ms| ms * 2.0 < self.cfg.ack_wait.as_millis() as f64)
                {
                    possible += 1;
                }
            }
        }
        (copies, want, possible)
    }

    /// Waits up to `ack_wait` for enough copies of `pos`; the write never
    /// fails because a machine is away.
    pub(super) async fn wait_durable(&self, pos: Pos) -> (usize, bool) {
        // Tokio's clock, the one the sleep below runs on, so that a test can
        // pause both.
        let deadline = tokio::time::Instant::now() + self.cfg.ack_wait;
        let mut rx = self.acks.subscribe();
        let mut waited = false;
        loop {
            let (copies, want, possible) = {
                let st = self.st.lock().await;
                self.copies_at(&st, pos)
            };
            if want >= 2 && copies >= want {
                return (copies, true);
            }
            // One machine, or the other holder is known to be away: there is
            // nobody to wait for, so a write never waits (a closed laptop
            // costs the studio nothing).
            if want < 2 || possible < want {
                return (copies, false);
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                // Whoever did not answer in time is not waited for again
                // until it answers.
                let mut st = self.st.lock().await;
                let layout = self.layout_locked(&st);
                for r in layout.replicas.iter().filter(|r| **r != self.me) {
                    if let Some(p) = st.peers.get_mut(r)
                        && p.acked < pos
                    {
                        p.missed_acks = p.missed_acks.saturating_add(1);
                    }
                }
                return (copies, false);
            }
            if !waited {
                waited = true;
                self.ack_waits.fetch_add(1, Ordering::Relaxed);
            }
            tokio::select! {
                _ = rx.changed() => {}
                _ = tokio::time::sleep(left) => {}
            }
        }
    }

    pub(super) fn durability(copies: usize, durable: bool) -> Durability {
        if durable {
            Durability::Replicated(copies)
        } else {
            Durability::Local(copies)
        }
    }

    /// A forwarded `Backend` call, at the owner or at any machine holding a
    /// copy (reads).
    pub(super) async fn handle_req(
        self: &Arc<Self>,
        _link: &Arc<Link>,
        req: Req,
        data: Vec<u8>,
    ) -> (Rep, Vec<u8>) {
        let fail = |e: Error| (Rep::fail(&e), vec![]);
        match req {
            Req::Put { key, cond } => {
                match self.owner_put(&key, Body::Bytes(data), cond.into()).await {
                    Ok((meta, pos)) => {
                        let (copies, durable) = self.wait_durable(pos).await;
                        (
                            Rep::Meta {
                                meta,
                                pos,
                                copies: copies as u32,
                                durable,
                            },
                            vec![],
                        )
                    }
                    Err(e) => fail(e),
                }
            }
            Req::Delete { key, cond } => match self.owner_delete(&key, cond.into()).await {
                Ok(pos) => {
                    let (copies, durable) = self.wait_durable(pos).await;
                    (
                        Rep::Done {
                            pos,
                            copies: copies as u32,
                            durable,
                        },
                        vec![],
                    )
                }
                Err(e) => fail(e),
            },
            Req::Head { key } => match self.store.head(&key).await {
                Ok(meta) => (Rep::Head { meta }, vec![]),
                Err(e) => fail(e),
            },
            Req::Get { key, version } => match self.store.get(&key, version.as_deref()).await {
                // Too much for one reply: the asker reads it in ranges.
                Ok((bytes, meta)) if bytes.len() > MAX_CONTENT => {
                    (Rep::Head { meta: Some(meta) }, vec![])
                }
                Ok((bytes, meta)) => (Rep::Bytes { meta }, bytes),
                Err(e) => fail(e),
            },
            Req::GetRange {
                key,
                version,
                offset,
                len,
            } => match self.store.get_range(&key, &version, offset, len).await {
                Ok(bytes) => (Rep::Range, bytes),
                Err(e) => fail(e),
            },
            Req::List { prefix } => match self.store.list(&prefix).await {
                Ok(items) => (Rep::List { items }, vec![]),
                Err(e) => fail(e),
            },
            Req::ListDir { folder } => match self.store.list_dir(&folder).await {
                Ok((files, folders)) => (Rep::ListDir { files, folders }, vec![]),
                Err(e) => fail(e),
            },
            Req::Versions { key } => match self.store.versions(&key).await {
                Ok(items) => (Rep::Versions { items }, vec![]),
                Err(e) => fail(e),
            },
            Req::Heads { after_key, max } => {
                let at = self.st.lock().await.log.tail();
                match self.store.list_after("", &after_key, max).await {
                    Ok(items) => {
                        let done = items.len() < max;
                        (Rep::Heads { items, done, at }, vec![])
                    }
                    Err(e) => fail(e),
                }
            }
        }
    }

    // ---- the owner takes pending changes --------------------------------

    pub(super) async fn handle_submit(
        self: &Arc<Self>,
        link: &Arc<Link>,
        ops: Vec<Pending>,
        data: Vec<u8>,
    ) -> Msg {
        if !self.st.lock().await.eras.owner().eq(&self.me) {
            return Msg::Error {
                kind: "not_owner".into(),
                message: NOT_OWNER.into(),
            };
        }
        let mut remap: HashMap<String, String> = HashMap::new();
        let mut stuck = HashSet::new();
        let mut outcomes = Vec::with_capacity(ops.len());
        for op in &ops {
            let o = self
                .apply_in_order(Some(link), op, &data, &mut remap, &mut stuck)
                .await;
            outcomes.push(o);
        }
        self.wake.notify_one();
        Msg::Submitted { outcomes }
    }

    /// The bytes of a pending write. A file fetched for it is a second copy
    /// (the store makes its own), gone when the [`Temp`] is dropped.
    async fn fetch_body(
        self: &Arc<Self>,
        link: Option<&Arc<Link>>,
        op: &Pending,
        data: &[u8],
    ) -> Result<(Body, Option<Temp>)> {
        let meta = op.meta.as_ref().expect("a put");
        // The owner's own outbox: the bytes are on this machine.
        let Some(link) = link else {
            let path = match &op.src {
                Src::Spool { key, version } => self.spool.version_file(key, version)?,
                Src::Data { key, version } => self.store.version_file(key, version)?,
            };
            return Ok((Body::File(path), None));
        };
        if let Some((off, len)) = op.body {
            let bytes = part_of(data, off, len)
                .ok_or_else(|| Error::Backend("a body outside its frame".into()))?;
            check_content(meta, bytes)?;
            return Ok((Body::Bytes(bytes.to_vec()), None));
        }
        let dl = match self.data_link(&link.peer).await {
            Some(l) => l,
            None => return Err(Error::Backend("no data link to the writer".into())),
        };
        let seed = self.store.head(&op.key).await.ok().flatten();
        let path = self.pull(&dl, op.src.clone(), meta, seed.as_ref()).await?;
        Ok((Body::File(path.clone()), Some(Temp(path))))
    }

    /// [`Inner::begin_write`] for a pending change.
    async fn begin_pending(&self) -> std::result::Result<Turn<'_>, Outcome> {
        let message = match self.begin_write().await {
            Ok(Some(turn)) => return Ok(turn),
            Ok(None) => NOT_OWNER.into(),
            Err(e) => e.to_string(),
        };
        Err(Outcome::Failed { message })
    }

    /// Logs a pending change whose version is already the head here.
    async fn log_visible(&self, turn: &Turn<'_>, head: ObjectMeta) -> Outcome {
        let mut st = self.st.lock().await;
        if !self.holds(&st, turn) {
            return Outcome::Failed {
                message: NOT_OWNER.into(),
            };
        }
        let op = Op::Put {
            meta: head.clone(),
            prev: None,
        };
        match self.commit_locked(&mut st, op) {
            Ok(pos) => {
                drop(st);
                self.wake.notify_one();
                Outcome::Applied { meta: head, pos }
            }
            Err(e) => Outcome::Failed {
                message: e.to_string(),
            },
        }
    }

    /// Applies a pending write under its own condition, with no merging.
    async fn put_as_written(
        self: &Arc<Self>,
        turn: &Turn<'_>,
        op: &Pending,
        meta: &ObjectMeta,
        body: Body,
        cond: Condition,
        remap: &mut HashMap<String, String>,
    ) -> Outcome {
        match self.put_in_turn(turn, &op.key, body, cond).await {
            Ok(Wrote::Moved(_)) => Outcome::Failed {
                message: NOT_OWNER.into(),
            },
            Ok(Wrote::Logged(m, pos)) => {
                remap.insert(meta.version.clone(), m.version.clone());
                Outcome::Applied { meta: m, pos }
            }
            Err(Error::Precondition(m)) => Outcome::Precondition { message: m },
            Err(e) => Outcome::Failed {
                message: e.to_string(),
            },
        }
    }

    /// [`Inner::apply_pending`], unless an earlier change to the same key could
    /// not be applied (`stuck`). The two stay in order: applied alone, a later
    /// write would become a conflict copy and the earlier one, when it is tried
    /// again, the file, and a later delete would be undone.
    async fn apply_in_order(
        self: &Arc<Self>,
        link: Option<&Arc<Link>>,
        op: &Pending,
        data: &[u8],
        remap: &mut HashMap<String, String>,
        stuck: &mut HashSet<String>,
    ) -> Outcome {
        if stuck.contains(&op.key) {
            return Outcome::Failed {
                message: "an earlier change to this file has to go first".into(),
            };
        }
        let o = self.apply_pending(link, op, data, remap).await;
        if matches!(o, Outcome::Failed { .. }) {
            stuck.insert(op.key.clone());
        }
        o
    }

    async fn apply_pending(
        self: &Arc<Self>,
        link: Option<&Arc<Link>>,
        op: &Pending,
        data: &[u8],
        remap: &mut HashMap<String, String>,
    ) -> Outcome {
        let base = op
            .base
            .as_ref()
            .map(|b| remap.get(b).cloned().unwrap_or_else(|| b.clone()));
        let Some(meta) = op.meta.as_ref() else {
            // A delete.
            let turn = match self.begin_pending().await {
                Ok(turn) => turn,
                Err(o) => return o,
            };
            let head = match self.store.head(&op.key).await {
                Ok(h) => h,
                Err(e) => {
                    return Outcome::Failed {
                        message: e.to_string(),
                    };
                }
            };
            return match head {
                None => Outcome::Merged,
                Some(h) if Some(&h.version) == base.as_ref() => {
                    match self.delete_in_turn(&turn, &op.key, Condition::None).await {
                        Ok(pos) => Outcome::Deleted { pos },
                        Err(e) => Outcome::Failed {
                            message: e.to_string(),
                        },
                    }
                }
                // Someone wrote after the deleter last looked: the write stays.
                Some(_) => Outcome::Kept,
            };
        };
        if op.overwrite {
            // Judged as any forwarded write: nothing to merge with.
            let (body, _fetched) = match self.fetch_body(link, op, data).await {
                Ok(b) => b,
                Err(e) => {
                    return Outcome::Failed {
                        message: e.to_string(),
                    };
                }
            };
            let turn = match self.begin_pending().await {
                Ok(turn) => turn,
                Err(o) => return o,
            };
            return self
                .put_as_written(&turn, op, meta, body, Condition::None, remap)
                .await;
        }
        // The head may be this very change, made visible here while it
        // waited (a version of its own, never written to the log). The owner
        // must log it, not take it for content it already holds.
        if matches!(Condition::from(op.cond.clone()), Condition::None) {
            let turn = match self.begin_pending().await {
                Ok(turn) => turn,
                Err(o) => return o,
            };
            if let Ok(Some(h)) = self.store.head(&op.key).await
                && h.version == meta.version
            {
                return self.log_visible(&turn, h).await;
            }
        }
        // Content first, before taking a turn.
        let cond: Condition = op.cond.clone().into();
        let head0 = self.store.head(&op.key).await.ok().flatten();
        // Only an unconditional write is done when its content is there
        // already; a conditional one still has to be judged.
        let have_same =
            matches!(cond, Condition::None) && head0.as_ref().is_some_and(|h| h.etag == meta.etag);
        let (body, _fetched) = if have_same {
            (None, None)
        } else {
            match self.fetch_body(link, op, data).await {
                Ok((b, fetched)) => (Some(b), fetched),
                Err(e) => {
                    return Outcome::Failed {
                        message: e.to_string(),
                    };
                }
            }
        };
        let turn = match self.begin_pending().await {
            Ok(turn) => turn,
            Err(o) => return o,
        };
        let head = match self.store.head(&op.key).await {
            Ok(h) => h,
            Err(e) => {
                return Outcome::Failed {
                    message: e.to_string(),
                };
            }
        };
        if let Some(h) = &head
            && h.etag == meta.etag
            && matches!(cond, Condition::None)
        {
            remap.insert(meta.version.clone(), h.version.clone());
            return Outcome::Merged;
        }
        // A remote divergent-tail replay after a lost log can return a version
        // the owner already holds and deleted; match `offer_unseen` and keep
        // the delete (a key left headless with no delete marker is still
        // restored). Skip this when draining our own outbox (`link.is_none()`),
        // where `self.store` already contains locally spooled versions and
        // local or incoming delete markers.
        if link.is_some()
            && head.is_none()
            && matches!(cond, Condition::None)
            && self.store.versions(&op.key).await.is_ok_and(|vs| {
                vs.first()
                    .is_some_and(|v| v.deleted && v.version > meta.version)
                    && vs.iter().any(|v| !v.deleted && v.version == meta.version)
            })
        {
            return Outcome::Kept;
        }
        let Some(body) = body else {
            // The head had this content when we looked, and changed since.
            return Outcome::Failed {
                message: "the key changed while it was being merged; it will be tried again".into(),
            };
        };
        let clean = match (&head, &base) {
            (None, _) => true,
            (Some(h), Some(b)) => &h.version == b,
            (Some(_), None) => false,
        };
        if !matches!(cond, Condition::None) {
            // A conditional write is evaluated as written; no merging.
            return self
                .put_as_written(&turn, op, meta, body, cond, remap)
                .await;
        }
        // An order (fence, lease, run record) is judged by its order even
        // when the change chains onto a version the owner just kept.
        if clean
            && merge::is_ordered(&op.key)
            && let Some(h) = &head
            && h.size <= self.cfg.inline_max as u64 * 4
            && meta.size <= self.cfg.inline_max as u64 * 4
        {
            let head_bytes = self.store.get(&op.key, None).await.map(|(b, _)| b);
            let in_bytes = match &body {
                Body::Bytes(b) => Ok(b.clone()),
                Body::File(p) => std::fs::read(p).map_err(Error::from),
            };
            if let (Ok(hb), Ok(ib)) = (head_bytes, in_bytes)
                && merge::resolve(&op.key, &hb, &ib, &op.name, op.ts_ms) == Resolution::KeepHead
            {
                remap.insert(meta.version.clone(), h.version.clone());
                return Outcome::Merged;
            }
        }
        if clean {
            return match self
                .put_in_turn(&turn, &op.key, body, Condition::None)
                .await
            {
                Ok(Wrote::Moved(_)) => Outcome::Failed {
                    message: NOT_OWNER.into(),
                },
                Ok(Wrote::Logged(m, pos)) => {
                    remap.insert(meta.version.clone(), m.version.clone());
                    Outcome::Applied { meta: m, pos }
                }
                Err(e) => Outcome::Failed {
                    message: e.to_string(),
                },
            };
        }
        // The key changed on the owner since the writer looked.
        let head = head.expect("not clean implies a head");
        let incoming_small = meta.size <= self.cfg.inline_max as u64 * 4
            && head.size <= self.cfg.inline_max as u64 * 4;
        let resolution = if incoming_small {
            let head_bytes = self.store.get(&op.key, None).await.map(|(b, _)| b);
            let in_bytes = match &body {
                Body::Bytes(b) => Ok(b.clone()),
                Body::File(p) => std::fs::read(p).map_err(Error::from),
            };
            match (head_bytes, in_bytes) {
                (Ok(h), Ok(i)) => merge::resolve(&op.key, &h, &i, &op.name, op.ts_ms),
                _ => Resolution::Copy(crate::feed::conflict_path(&op.key, &op.name, op.ts_ms)),
            }
        } else {
            Resolution::Copy(crate::feed::conflict_path(&op.key, &op.name, op.ts_ms))
        };
        match resolution {
            Resolution::KeepHead => {
                remap.insert(meta.version.clone(), head.version.clone());
                Outcome::Merged
            }
            Resolution::TakeIncoming => {
                match self
                    .put_in_turn(&turn, &op.key, body, Condition::None)
                    .await
                {
                    Ok(Wrote::Moved(_)) => Outcome::Failed {
                        message: NOT_OWNER.into(),
                    },
                    Ok(Wrote::Logged(m, pos)) => {
                        remap.insert(meta.version.clone(), m.version.clone());
                        Outcome::Applied { meta: m, pos }
                    }
                    Err(e) => Outcome::Failed {
                        message: e.to_string(),
                    },
                }
            }
            Resolution::Copy(mut ckey) => {
                // The copy may be there already: the writer did not hear the
                // answer and asks again. Another one of the same second gets
                // a name of its own.
                let mut ts_ms = op.ts_ms;
                loop {
                    match self.store.head(&ckey).await {
                        Ok(None) => break,
                        Ok(Some(h)) if h.etag == meta.etag => {
                            remap.insert(meta.version.clone(), head.version.clone());
                            let pos = self.st.lock().await.log.tail();
                            return Outcome::Copy { key: h.key, pos };
                        }
                        Ok(Some(_)) => {
                            ts_ms += 1000;
                            ckey = crate::feed::conflict_path(&op.key, &op.name, ts_ms);
                        }
                        Err(e) => {
                            return Outcome::Failed {
                                message: e.to_string(),
                            };
                        }
                    }
                }
                match self.put_in_turn(&turn, &ckey, body, Condition::None).await {
                    Ok(Wrote::Moved(_)) => Outcome::Failed {
                        message: NOT_OWNER.into(),
                    },
                    Ok(Wrote::Logged(m, pos)) => {
                        self.st.lock().await.conflict_copies += 1;
                        remap.insert(meta.version.clone(), head.version.clone());
                        Outcome::Copy { key: m.key, pos }
                    }
                    Err(e) => Outcome::Failed {
                        message: e.to_string(),
                    },
                }
            }
        }
    }

    // ---- writes from any machine ----------------------------------------

    /// Reaches the owner's control link, dialing once if there is none.
    async fn owner_ctl(self: &Arc<Self>, owner: &str) -> Option<Arc<Link>> {
        if let Some(l) = self.ctl_link(owner) {
            return Some(l);
        }
        // One quick try; the tick keeps trying in the background.
        match tokio::time::timeout(Duration::from_secs(3), self.dial_chan(owner, Chan::Control))
            .await
        {
            Ok(Ok(l)) => Some(l),
            _ => self.ctl_link(owner),
        }
    }

    pub(super) async fn write_put(
        self: &Arc<Self>,
        key: &str,
        body: Body,
        cond: Condition,
    ) -> Result<(ObjectMeta, Durability)> {
        let mut body = body;
        for attempt in 0..6u32 {
            let owner = {
                let st = self.st.lock().await;
                st.eras.owner().to_string()
            };
            if owner == self.me {
                match self
                    .owner_put_try(
                        key,
                        std::mem::replace(&mut body, Body::Bytes(vec![])),
                        cond.clone(),
                    )
                    .await
                {
                    Ok(Ok((meta, pos))) => {
                        let (copies, durable) = self.wait_durable(pos).await;
                        return Ok((meta, Self::durability(copies, durable)));
                    }
                    Ok(Err(e)) => return Err(e),
                    // The era moved between looking and writing: look again.
                    Err(b) => {
                        body = b;
                        continue;
                    }
                }
            }
            let t0 = Instant::now();
            match self.forward_put(&owner, key, &body, &cond).await {
                Ok((meta, pos, copies, durable)) => {
                    let t1 = t0.elapsed();
                    self.wait_applied(pos).await;
                    tracing::debug!(%key, ?t1, applied_wait = ?t0.elapsed() - t1, %pos, "replica: forwarded write");
                    return Ok((meta, Self::durability(copies as usize, durable)));
                }
                Err(Fwd::Remote(e)) if is_not_owner(&e) && attempt < 5 => {
                    tokio::time::sleep(self.cfg.timing.interval).await;
                    continue;
                }
                Err(Fwd::Remote(e)) => return Err(e),
                Err(Fwd::Unreachable(why)) => {
                    if matches!(cond, Condition::None) {
                        let meta = self.save_pending_put(key, body).await?;
                        return Ok((meta, Durability::Pending));
                    }
                    // An ordered write cannot wait in an outbox: this
                    // machine needs the authority, and takes it as soon as
                    // the owner is confirmed gone.
                    self.want_authority().await;
                    let name = self.owner_name(&owner).await;
                    let _ = why;
                    return Err(Error::Backend(unreachable_msg(&name)));
                }
            }
        }
        Err(Error::Backend(
            "the volume's owner keeps changing; try again".into(),
        ))
    }

    /// Records that this machine needs to order writes itself.
    pub(super) async fn want_authority(&self) {
        let mut st = self.st.lock().await;
        st.authority_wanted = Some(Instant::now());
        drop(st);
        self.tick_wake.notify_one();
    }

    pub(super) async fn owner_name(&self, id: &str) -> String {
        let st = self.st.lock().await;
        st.members
            .get(id)
            .map(|m| m.name.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| id.to_string())
    }

    /// Waits (briefly) for our own copy to apply `pos`, so a read right
    /// after a forwarded write sees it.
    pub(super) async fn wait_applied(&self, pos: Pos) {
        if self.is_client.load(Ordering::SeqCst) {
            return;
        }
        let mut rx = self.applied_tx.subscribe();
        let deadline = Instant::now() + self.cfg.ack_wait * 2;
        while *rx.borrow() < pos {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            tokio::select! {
                r = rx.changed() => { if r.is_err() { return; } }
                _ = tokio::time::sleep(left) => return,
            }
        }
    }

    async fn forward_put(
        self: &Arc<Self>,
        owner: &str,
        key: &str,
        body: &Body,
        cond: &Condition,
    ) -> std::result::Result<(ObjectMeta, Pos, u32, bool), Fwd> {
        let size = body.size();
        if size > self.cfg.push_max as u64 {
            return self.forward_big(owner, key, body, cond).await;
        }
        let bytes = match body {
            Body::Bytes(b) => b.clone(),
            Body::File(p) => std::fs::read(p).map_err(|e| Fwd::Remote(e.into()))?,
        };
        let link = if bytes.len() <= self.cfg.inline_max {
            self.owner_ctl(owner).await
        } else {
            self.data_link(owner).await
        };
        let Some(link) = link else {
            return Err(Fwd::Unreachable("no link".into()));
        };
        let to = self.cfg.data_timeout;
        match link
            .call_strict(
                Msg::Req(Req::Put {
                    key: key.to_string(),
                    cond: Cond::from(cond.clone()),
                }),
                &bytes,
                to,
            )
            .await
        {
            Ok((
                Msg::Rep(Rep::Meta {
                    meta,
                    pos,
                    copies,
                    durable,
                }),
                _,
            )) => Ok((meta, pos, copies, durable)),
            Ok((Msg::Rep(Rep::Fail { kind, message }), _)) => {
                Err(Fwd::Remote(Rep::into_error(&kind, message)))
            }
            Ok(_) => Err(Fwd::Remote(Error::Backend("unexpected reply".into()))),
            Err(CallError::Closed | CallError::Timeout) => {
                Err(Fwd::Unreachable("no answer".into()))
            }
            Err(CallError::Io(e)) => Err(Fwd::Unreachable(e.to_string())),
        }
    }

    /// A large write by a non-owner: spool it, let the owner pull it in
    /// blocks (resumable), and wait for what it did.
    async fn forward_big(
        self: &Arc<Self>,
        owner: &str,
        key: &str,
        body: &Body,
        cond: &Condition,
    ) -> std::result::Result<(ObjectMeta, Pos, u32, bool), Fwd> {
        let Some(link) = self.owner_ctl(owner).await else {
            return Err(Fwd::Unreachable("no link".into()));
        };
        let meta = match body {
            Body::Bytes(b) => self.spool.put(key, b.clone(), Condition::None).await,
            Body::File(p) => self.spool.put_file(key, p, Condition::None).await,
        }
        .map_err(Fwd::Remote)?;
        let p = Pending {
            id: crate::new_id(),
            key: key.to_string(),
            meta: Some(meta.clone()),
            base: None,
            cond: Cond::from(cond.clone()),
            machine: self.me.clone(),
            name: self.name.clone(),
            ts_ms: self.wall_ms(),
            src: Src::Spool {
                key: key.to_string(),
                version: meta.version.clone(),
            },
            body: None,
            overwrite: matches!(cond, Condition::None),
        };
        let r = link
            .call(Msg::Submit { ops: vec![p] }, &[], self.cfg.data_timeout * 4)
            .await;
        let _ = self.spool.purge_version(key, &meta.version).await;
        match r {
            Ok((Msg::Submitted { outcomes }, _)) => match outcomes.into_iter().next() {
                Some(Outcome::Applied { meta, pos }) => Ok((meta, pos, 1, false)),
                Some(Outcome::Precondition { message }) => {
                    Err(Fwd::Remote(Error::Precondition(message)))
                }
                Some(Outcome::Failed { message }) => Err(Fwd::Remote(Error::Backend(message))),
                _ => Err(Fwd::Remote(Error::Backend("unexpected outcome".into()))),
            },
            Ok((Msg::Error { kind, message }, _)) => {
                Err(Fwd::Remote(Rep::into_error(&kind, message)))
            }
            Ok(_) => Err(Fwd::Remote(Error::Backend("unexpected reply".into()))),
            Err(_) => Err(Fwd::Unreachable("no answer".into())),
        }
    }

    /// Many unconditional writes: at the owner they are one batch (one disk
    /// barrier, one run of log records, one wait for the second copy).
    pub(super) async fn write_many(
        self: &Arc<Self>,
        items: Vec<(String, Vec<u8>)>,
    ) -> Result<Vec<ObjectMeta>> {
        let unique = items
            .iter()
            .map(|(k, _)| k.as_str())
            .collect::<HashSet<_>>()
            .len()
            == items.len();
        let items: Vec<(String, Body)> = if unique && !items.is_empty() {
            match self.owner_put_many(items).await? {
                Ok((metas, last)) => {
                    self.wait_durable(last).await;
                    return Ok(metas);
                }
                Err(items) => items,
            }
        } else {
            items
                .into_iter()
                .map(|(k, b)| (k, Body::Bytes(b)))
                .collect()
        };
        let mut out = Vec::with_capacity(items.len());
        for (k, b) in items {
            out.push(self.write_put(&k, b, Condition::None).await?.0);
        }
        Ok(out)
    }

    /// A batch at the owner, logged as one run; hands the bodies back when
    /// this machine is not the owner (any more).
    async fn owner_put_many(
        &self,
        items: Vec<(String, Vec<u8>)>,
    ) -> Result<std::result::Result<(Vec<ObjectMeta>, Pos), Vec<(String, Body)>>> {
        let Some(turn) = self.begin_write().await? else {
            return Ok(Err(items
                .into_iter()
                .map(|(k, b)| (k, Body::Bytes(b)))
                .collect()));
        };
        let keys: Vec<String> = items.iter().map(|(k, _)| k.clone()).collect();
        let prevs = self.store.heads(keys.clone()).await?;
        self.write_intent(
            &turn,
            Intent {
                keys: keys.into_iter().map(|k| (k, false)).collect(),
                prev: prevs.clone(),
                ..Default::default()
            },
        )?;
        let metas = match self.store.put_many(items).await {
            Ok(m) => m,
            Err(e) => {
                // Some of the files may be in place: the log must know them.
                if let Err(e) = self.recover_intent_gated().await {
                    tracing::warn!(error = %e, "replica: a failed batch could not be logged yet");
                }
                self.wake.notify_one();
                return Err(e);
            }
        };
        let ops = metas
            .iter()
            .zip(prevs)
            .map(|(meta, prev)| Op::Put {
                meta: meta.clone(),
                prev,
            })
            .collect();
        if let Some(last) = self.settle(&turn, ops).await? {
            return Ok(Ok((metas, last)));
        }
        let bodies = metas
            .into_iter()
            .map(|m| {
                let path = self.store.version_file(&m.key, &m.version)?;
                Ok((m.key, Body::File(path)))
            })
            .collect::<Result<_>>()?;
        Ok(Err(bodies))
    }

    pub(super) async fn write_delete(
        self: &Arc<Self>,
        key: &str,
        cond: Condition,
    ) -> Result<Durability> {
        for attempt in 0..6u32 {
            let owner = self.st.lock().await.eras.owner().to_string();
            if owner == self.me {
                match self.owner_delete(key, cond.clone()).await {
                    Ok(pos) => {
                        let (copies, durable) = self.wait_durable(pos).await;
                        return Ok(Self::durability(copies, durable));
                    }
                    Err(e) if is_not_owner(&e) => continue,
                    Err(e) => return Err(e),
                }
            }
            let link = self.owner_ctl(&owner).await;
            let r = match link {
                Some(l) => {
                    l.call(
                        Msg::Req(Req::Delete {
                            key: key.to_string(),
                            cond: Cond::from(cond.clone()),
                        }),
                        &[],
                        self.cfg.call_timeout,
                    )
                    .await
                }
                None => Err(CallError::Closed),
            };
            match r {
                Ok((
                    Msg::Rep(Rep::Done {
                        pos,
                        copies,
                        durable,
                    }),
                    _,
                )) => {
                    self.wait_applied(pos).await;
                    return Ok(Self::durability(copies as usize, durable));
                }
                Ok((Msg::Rep(Rep::Fail { kind, message }), _)) => {
                    let e = Rep::into_error(&kind, message);
                    if is_not_owner(&e) && attempt < 5 {
                        tokio::time::sleep(self.cfg.timing.interval).await;
                        continue;
                    }
                    return Err(e);
                }
                Ok(_) => return Err(Error::Backend("unexpected reply".into())),
                Err(_) => {
                    if matches!(cond, Condition::None) {
                        self.save_pending_delete(key).await?;
                        return Ok(Durability::Pending);
                    }
                    self.want_authority().await;
                    let name = self.owner_name(&owner).await;
                    return Err(Error::Backend(unreachable_msg(&name)));
                }
            }
        }
        Err(Error::Backend(
            "the volume's owner keeps changing; try again".into(),
        ))
    }

    // ---- saved for later --------------------------------------------------

    async fn pending_base(&self, key: &str) -> Option<String> {
        {
            let st = self.st.lock().await;
            if let Some(p) = st.outbox.items().iter().rev().find(|p| p.key == key) {
                return p.meta.as_ref().map(|m| m.version.clone());
            }
        }
        if self.is_client.load(Ordering::SeqCst) {
            return None;
        }
        self.store.head(key).await.ok().flatten().map(|h| h.version)
    }

    pub(super) async fn save_pending_put(&self, key: &str, body: Body) -> Result<ObjectMeta> {
        let mut base = self.pending_base(key).await;
        let meta = match body {
            Body::Bytes(b) => self.spool.put(key, b, Condition::None).await?,
            Body::File(p) => self.spool.put_file(key, &p, Condition::None).await?,
        };
        let mut st = self.st.lock().await;
        if key.starts_with(crate::feed::DEVICES_PREFIX) {
            // A presence record keeps only its newest version (the spool
            // just dropped the older ones), so an older saved heartbeat
            // can never be sent. It is replaced, and the new one follows
            // whatever the oldest of them followed.
            let older: Vec<(String, Option<String>)> = st
                .outbox
                .items()
                .iter()
                .filter(|p| p.key == key && p.meta.is_some() && matches!(p.src, Src::Spool { .. }))
                .map(|p| (p.id.clone(), p.base.clone()))
                .collect();
            for (i, (id, old_base)) in older.into_iter().enumerate() {
                if i == 0 {
                    base = old_base;
                }
                st.outbox.remove(&id)?;
            }
        }
        st.outbox.add(Pending {
            id: crate::new_id(),
            key: key.to_string(),
            meta: Some(meta.clone()),
            base,
            cond: Cond::None,
            machine: self.me.clone(),
            name: self.name.clone(),
            ts_ms: self.wall_ms(),
            src: Src::Spool {
                key: key.to_string(),
                version: meta.version.clone(),
            },
            body: None,
            overwrite: false,
        })?;
        if !self.is_client.load(Ordering::SeqCst) {
            let path = self.spool.version_file(key, &meta.version)?;
            self.store
                .apply_put(meta.clone(), ApplySource::File { path, link: true })
                .await?;
        }
        Ok(meta)
    }

    pub(super) async fn save_pending_delete(&self, key: &str) -> Result<()> {
        let base = self.pending_base(key).await;
        let mut st = self.st.lock().await;
        st.outbox.add(Pending {
            id: crate::new_id(),
            key: key.to_string(),
            meta: None,
            base,
            cond: Cond::None,
            machine: self.me.clone(),
            name: self.name.clone(),
            ts_ms: self.wall_ms(),
            src: Src::Data {
                key: key.to_string(),
                version: String::new(),
            },
            body: None,
            overwrite: false,
        })?;
        if !self.is_client.load(Ordering::SeqCst) {
            self.store
                .apply_delete(key, &FsBackend::new_version())
                .await?;
        }
        Ok(())
    }

    /// Forgets saved changes whose bytes are gone from this machine: they
    /// can never be sent or applied, and keeping them made every pass over
    /// the outbox fail again (and log the same warning) without end. This
    /// is what an older build left behind for a device's presence record.
    async fn forget_lost_changes(&self) {
        let mut st = self.st.lock().await;
        let lost: Vec<Pending> = st
            .outbox
            .items()
            .iter()
            .filter(|p| {
                p.meta.is_some()
                    && !match &p.src {
                        Src::Spool { key, version } => self.spool.version_file(key, version),
                        Src::Data { key, version } => self.store.version_file(key, version),
                    }
                    .is_ok_and(|f| f.is_file())
            })
            .cloned()
            .collect();
        for p in lost {
            tracing::warn!(key = %p.key, "replica: dropped a saved change whose content is gone");
            let _ = st.outbox.remove(&p.id);
        }
    }

    /// Hands the outbox to the owner once this machine is caught up with it:
    /// a full copy still under way may yet find that the owner has the change,
    /// or what it follows.
    pub(super) async fn submit_outbox(self: &Arc<Self>) {
        self.forget_lost_changes().await;
        if self.drain_own_outbox().await {
            return;
        }
        let (owner, ops, caught_up) = {
            let st = self.st.lock().await;
            if st.outbox.is_empty() || st.eras.owner() == self.me {
                return;
            }
            let owner = st.eras.owner().to_string();
            let owner_tail = st.peers.get(&owner).map_or(Pos::ZERO, |p| p.tail);
            let client = self.is_client.load(Ordering::SeqCst);
            (
                owner,
                st.outbox
                    .items()
                    .iter()
                    .take(200)
                    .cloned()
                    .collect::<Vec<_>>(),
                client || (self.copy_complete(&st) && st.log.tail() >= owner_tail),
            )
        };
        if !caught_up {
            return;
        }
        if self
            .submitting
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let r = self.submit_ops(&owner, ops).await;
        self.submitting.store(false, Ordering::SeqCst);
        if let Err(e) = r {
            tracing::debug!(error = %e, "replica: the outbox waits");
        }
    }

    /// This machine owns the volume and holds changes it saved while it
    /// did not (it stepped down, then got the volume back): they are applied
    /// here, in order, by the same rules the owner applies anyone's. Returns
    /// whether this machine is the owner (nothing is sent to anyone).
    async fn drain_own_outbox(self: &Arc<Self>) -> bool {
        if self.st.lock().await.eras.owner() != self.me {
            return false;
        }
        let ops: Vec<Pending> = {
            let st = self.st.lock().await;
            st.outbox.items().iter().take(200).cloned().collect()
        };
        if ops.is_empty() {
            return true;
        }
        if self
            .submitting
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return true;
        }
        let mut remap: HashMap<String, String> = HashMap::new();
        let mut stuck = HashSet::new();
        for op in &ops {
            let o = self
                .apply_in_order(None, op, &[], &mut remap, &mut stuck)
                .await;
            tracing::debug!(key = %op.key, detail = ?o, "replica: applied own saved change");
            if let Outcome::Failed { message } = &o {
                tracing::warn!(key = %op.key, %message, "replica: could not apply a saved change here yet");
                continue;
            }
            let mut st = self.st.lock().await;
            let _ = st.outbox.remove(&op.id);
            if let (Outcome::Applied { meta: new, .. }, Some(old)) = (&o, &op.meta) {
                let _ = st.outbox.rebase(&old.version, &new.version);
            }
            drop(st);
            if let (Some(_), Src::Spool { key, version }) = (&op.meta, &op.src) {
                let _ = self.spool.purge_version(key, version).await;
            }
        }
        self.submitting.store(false, Ordering::SeqCst);
        self.wake.notify_one();
        true
    }

    async fn submit_ops(self: &Arc<Self>, owner: &str, mut ops: Vec<Pending>) -> Result<()> {
        let Some(link) = self.ctl_link(owner) else {
            return Err(Error::Backend("owner not connected".into()));
        };
        // Small bodies travel in the frame; large ones are pulled.
        let mut data: Vec<u8> = vec![];
        for op in &mut ops {
            op.body = None;
            if let Some(m) = &op.meta
                && m.size <= self.cfg.inline_max as u64
                && data.len() + (m.size as usize) < (1 << 20)
            {
                let r = match &op.src {
                    Src::Spool { key, version } => self.spool.get(key, Some(version)).await,
                    Src::Data { key, version } => self.store.get(key, Some(version)).await,
                };
                if let Ok((bytes, _)) = r {
                    op.body = Some((data.len() as u64, bytes.len() as u64));
                    data.extend_from_slice(&bytes);
                }
            }
        }
        let n = ops.len();
        let to = self.cfg.data_timeout * 4;
        let (reply, _) = link
            .call(Msg::Submit { ops: ops.clone() }, &data, to)
            .await
            .map_err(|e| Error::Backend(e.to_string()))?;
        let outcomes = match reply {
            Msg::Submitted { outcomes } => outcomes,
            Msg::Error { kind, message } => return Err(Rep::into_error(&kind, message)),
            _ => return Err(Error::Backend("unexpected reply".into())),
        };
        if outcomes.len() != n {
            return Err(Error::Backend("short answer".into()));
        }
        for (op, o) in ops.iter().zip(outcomes) {
            tracing::debug!(key = %op.key, outcome = ?std::mem::discriminant(&o), detail = ?o, "replica: owner took a change");
            if let Outcome::Failed { message } = &o {
                tracing::warn!(key = %op.key, %message, "replica: the owner could not take a change yet");
                continue;
            }
            // An applied change comes back in the log. After any other answer
            // the owner's version is not this one, and the change stays in
            // the outbox (and counts as waiting) until that version is here.
            // The owner answers the same when it is asked again.
            if !matches!(o, Outcome::Applied { .. } | Outcome::Deleted { .. })
                && let Err(e) = self.take_owners_version(owner, op).await
            {
                tracing::warn!(key = %op.key, error = %e, "replica: could not take the owner's version yet");
                continue;
            }
            let mut st = self.st.lock().await;
            st.outbox.remove(&op.id)?;
            if let (Outcome::Applied { meta: new, .. }, Some(old)) = (&o, &op.meta) {
                st.outbox.rebase(&old.version, &new.version)?;
            }
            drop(st);
            if let (Some(_), Src::Spool { key, version }) = (&op.meta, &op.src) {
                let _ = self.spool.purge_version(key, version).await;
            }
        }
        self.wake.notify_one();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::era::EraRec;
    use super::super::link::{Counters, Handler};
    use super::super::node::{Config, PeerLinks, ReplicaNode};
    use super::super::simnet::SimNet;
    use super::super::wire::RecordW;
    use super::*;

    async fn open(dir: &std::path::Path) -> ReplicaNode {
        let (transport, _) = SimNet::new().join("studio");
        ReplicaNode::open(
            Config::fast(),
            "studio",
            "studio",
            dir,
            FsBackend::new(dir.join("data")),
            Arc::new(transport),
            vec![],
        )
        .await
        .unwrap()
    }

    async fn laptop_takes_over(node: &ReplicaNode) {
        takes_over(node, "laptop").await;
    }

    async fn takes_over(node: &ReplicaNode, who: &str) {
        let base = node.inner.st.lock().await.log.tail();
        takes_over_at(node, who, base).await;
    }

    async fn takes_over_at(node: &ReplicaNode, who: &str, base: Pos) {
        let mut st = node.inner.st.lock().await;
        let rec = EraRec {
            epoch: st.eras.epoch() + 1,
            owner: who.into(),
            base,
            at_ms: 0,
        };
        assert!(st.eras.adopt(rec));
        super::super::node::save_eras(&node.inner.dir, &st.eras).unwrap();
    }

    /// The machine crashed with a write in the store and not in the log,
    /// after another machine took the volume. The change is not lost, and
    /// the head does not stay at a version no log knows.
    #[tokio::test]
    async fn a_crash_in_a_write_the_volume_moved_away_from_hands_the_change_over() {
        let dir = tempfile::tempdir().unwrap();
        let node = open(dir.path()).await;
        let (before, _) = node
            .inner
            .owner_put("a", Body::Bytes(b"before".to_vec()), Condition::None)
            .await
            .unwrap();
        {
            let turn = node.inner.begin_write().await.unwrap().unwrap();
            let keys = vec![("a".to_string(), false), ("untouched".to_string(), false)];
            let i = Intent {
                keys,
                prev: vec![Some(before.clone()), None],
                ..Default::default()
            };
            node.inner.write_intent(&turn, i).unwrap();
            node.inner
                .store
                .put("a", b"during".to_vec(), Condition::None)
                .await
                .unwrap();
            laptop_takes_over(&node).await;
        }
        drop(node);

        let node = open(dir.path()).await;
        assert_eq!(
            node.inner.store.head("a").await.unwrap(),
            Some(before.clone())
        );
        let st = node.inner.st.lock().await;
        assert_eq!(st.log.tail(), Pos { epoch: 1, seq: 1 });
        let [p] = st.outbox.items() else {
            panic!("one change waits: {:?}", st.outbox.items());
        };
        assert_eq!(
            (p.key.as_str(), p.base.as_ref()),
            ("a", Some(&before.version))
        );
        assert!(!node.inner.intent_path().exists());
    }

    /// A batch that fails half way leaves files in place: they are logged,
    /// so the other machines get what this one shows.
    #[tokio::test]
    async fn a_batch_that_fails_half_way_logs_the_files_that_landed() {
        let dir = tempfile::tempdir().unwrap();
        let node = open(dir.path()).await;
        // A file where the versions of `bad/...` need a folder.
        std::fs::create_dir_all(dir.path().join("data/versions")).unwrap();
        std::fs::write(dir.path().join("data/versions/bad.d"), b"").unwrap();
        let items = ["bad/x", "good/1", "good/2"].map(|k| (k.to_string(), b"v".to_vec()));
        node.inner.write_many(items.to_vec()).await.unwrap_err();
        let landed = node.inner.store.list("").await.unwrap();
        assert!(!landed.is_empty());
        let st = node.inner.st.lock().await;
        let mut logged: Vec<ObjectMeta> = st
            .log
            .range(Pos::ZERO, st.log.tail())
            .into_iter()
            .map(|r| match r.op {
                Op::Put { meta, .. } => meta,
                op => panic!("{op:?}"),
            })
            .collect();
        logged.sort_by(|a, b| a.key.cmp(&b.key));
        assert_eq!(logged, landed);
    }

    /// Losing the volume during a delete puts the key back and says so.
    #[tokio::test]
    async fn a_delete_the_volume_moved_away_from_is_undone() {
        let dir = tempfile::tempdir().unwrap();
        let node = open(dir.path()).await;
        let (meta, pos) = node
            .inner
            .owner_put("a", Body::Bytes(b"x".to_vec()), Condition::None)
            .await
            .unwrap();
        let turn = node.inner.begin_write().await.unwrap().unwrap();
        laptop_takes_over(&node).await;
        let e = node
            .inner
            .delete_in_turn(&turn, "a", Condition::None)
            .await
            .unwrap_err();
        assert!(is_not_owner(&e), "{e}");
        assert_eq!(node.inner.store.head("a").await.unwrap(), Some(meta));
        assert_eq!(node.inner.st.lock().await.log.tail(), pos);
    }

    async fn put(node: &ReplicaNode, key: &str, bytes: &[u8]) -> ObjectMeta {
        let body = Body::Bytes(bytes.to_vec());
        let r = node.inner.owner_put(key, body, Condition::None).await;
        r.unwrap().0
    }

    /// A write of `keys` that wrote its intent and went no further.
    async fn unfinished_write(node: &ReplicaNode, keys: &[(&str, Option<&ObjectMeta>)]) {
        let turn = node.inner.begin_write().await.unwrap().unwrap();
        let i = Intent {
            keys: keys.iter().map(|(k, _)| (k.to_string(), false)).collect(),
            prev: keys.iter().map(|(_, p)| p.cloned()).collect(),
            ..Default::default()
        };
        node.inner.write_intent(&turn, i).unwrap();
    }

    /// `a` was written when the crash came, after the laptop took over.
    /// Returns the head before and the one that landed.
    async fn landed_and_lost(node: &ReplicaNode) -> (ObjectMeta, ObjectMeta) {
        let before = put(node, "a", b"before").await;
        unfinished_write(node, &[("a", Some(&before))]).await;
        let store = &node.inner.store;
        let during = store.put("a", b"during".to_vec(), Condition::None).await;
        laptop_takes_over(node).await;
        (before, during.unwrap())
    }

    /// An empty file the laptop wrote as its first record.
    fn from_laptop(key: &str) -> Record {
        let meta = ObjectMeta {
            key: key.into(),
            size: 0,
            etag: crate::sha256_hex(b""),
            version: FsBackend::new_version(),
            modified_ms: crate::now_ms(),
        };
        Record {
            pos: Pos { epoch: 2, seq: 1 },
            op: Op::Put { meta, prev: None },
            at_ms: crate::now_ms(),
        }
    }

    /// A link to a laptop that answers every request with `heads`. The
    /// second value is the laptop's end.
    fn laptop_link(chan: Chan, heads: Vec<ObjectMeta>) -> (Arc<Link>, Arc<Link>) {
        laptop_link_with(
            chan,
            Arc::new(move |link, frame, _| {
                let items = heads.clone();
                Box::pin(async move {
                    let at = Pos { epoch: 2, seq: 1 };
                    let done = true;
                    link.reply(frame.id, Msg::Rep(Rep::Heads { items, done, at }), &[])
                        .await;
                })
            }),
        )
    }

    fn laptop_link_with(chan: Chan, answer: Handler) -> (Arc<Link>, Arc<Link>) {
        let (a, b) = tokio::io::duplex(1 << 16);
        let end = |stream, peer: &str, initiated| {
            Link::spawn(
                Box::new(stream),
                peer.into(),
                peer.into(),
                chan,
                initiated,
                Arc::new(Counters::default()),
                answer.clone(),
                |_| {},
            )
        };
        (end(a, "laptop", true), end(b, "studio", false))
    }

    /// What a peer asks for, or says it has, is not taken at its word: no
    /// memory for a block of any size, no file outside the incoming folder.
    #[tokio::test]
    async fn a_peers_numbers_and_names_are_checked() {
        let dir = tempfile::tempdir().unwrap();
        let node = open(dir.path()).await;
        let content = Body::Bytes(b"content".to_vec());
        let (m, _) = node
            .inner
            .owner_put("a", content, Condition::None)
            .await
            .unwrap();
        let src = || Src::Data {
            key: "a".into(),
            version: m.version.clone(),
        };
        assert_eq!(
            node.inner.handle_block(src(), 1 << 20, 0).await.unwrap(),
            b"content"
        );
        for (block, idx) in [(0, 0), (1 << 30, 0), (1 << 20, u64::MAX)] {
            let e = node.inner.handle_block(src(), block, idx).await;
            assert_eq!(e.unwrap_err().tag(), "invalid_argument", "{block} {idx}");
        }
        for block in [0, 1 << 30] {
            let r = node.inner.handle_hashes(src(), block, 0, 1).await;
            assert!(matches!(r, Msg::Error { .. }), "{block}: {r:?}");
        }

        let (link, _laptop) = laptop_link(Chan::Data, vec![]);
        let out = dir.path().join("out");
        for (etag, size) in [
            (format!("{}/x", out.display()), 5),
            ("../../x".into(), 5),
            (m.etag.clone(), u64::MAX),
        ] {
            let meta = ObjectMeta {
                etag: etag.clone(),
                size,
                ..m.clone()
            };
            std::fs::create_dir_all(&out).unwrap();
            // The peer never answers: only a refusal comes back at once.
            let pull = node.inner.pull(&link, src(), &meta, None);
            let refused = tokio::time::timeout(std::time::Duration::from_secs(1), pull).await;
            let e = refused.expect("refused at once").unwrap_err();
            assert_eq!(e.tag(), "invalid_argument", "{etag}");
            assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0, "{etag}");
        }
    }

    /// `a` is back at `before` and `during` waits for the owner, once.
    async fn assert_handed_over(node: &ReplicaNode, before: &ObjectMeta, during: &ObjectMeta) {
        let head = node.inner.store.head("a").await.unwrap();
        assert_eq!(head.as_ref(), Some(before));
        let st = node.inner.st.lock().await;
        let [p] = st.outbox.items() else {
            panic!("one change waits: {:?}", st.outbox.items());
        };
        assert_eq!(p.meta.as_ref(), Some(during));
        assert_eq!(p.base.as_ref(), Some(&before.version));
        assert!(!node.inner.intent_path().exists());
    }

    /// An intent that cannot be read may name heads the log does not know:
    /// nothing is written over it, and it stays for someone to look at.
    #[tokio::test]
    async fn an_unreadable_intent_stops_writes_and_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let node = open(dir.path()).await;
        let before = put(&node, "a", b"before").await;
        let intent = node.inner.intent_path();
        let torn = br#"{"keys":[["a",fal"#;
        std::fs::write(&intent, torn).unwrap();
        node.inner.recover_intent().await.unwrap_err();
        let body = Body::Bytes(b"after".to_vec());
        let r = node.inner.owner_put("a", body, Condition::None).await;
        assert!(!is_not_owner(&r.unwrap_err()));
        let items = vec![("a".to_string(), b"after".to_vec())];
        node.inner.write_many(items).await.unwrap_err();
        node.inner
            .owner_delete("a", Condition::None)
            .await
            .unwrap_err();
        assert_eq!(node.inner.store.head("a").await.unwrap(), Some(before));

        // Nor does the log move past it.
        laptop_takes_over(&node).await;
        let tail = node.inner.st.lock().await.log.tail();
        let (link, _laptop) = laptop_link(Chan::Control, vec![]);
        let rec = from_laptop("b");
        let recs = vec![RecordW {
            pos: rec.pos,
            op: rec.op,
            at_ms: rec.at_ms,
            body: Some((0, 0)),
        }];
        let m = node.inner.handle_append(&link, 2, recs, vec![]).await;
        assert!(matches!(m, Msg::Error { .. }), "{m:?}");
        let m = node.inner.handle_snapshot(&link, rec.pos).await;
        assert!(matches!(m, Msg::Error { .. }), "{m:?}");
        assert_eq!(node.inner.st.lock().await.log.tail(), tail);
        assert_eq!(std::fs::read(&intent).unwrap(), torn);
    }

    /// The machine comes back to a log that already holds the new owner's
    /// records, with an intent of an earlier era or of an older build.
    #[tokio::test]
    async fn an_old_intent_hands_over_what_landed_and_leaves_newer_heads() {
        for old_build in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let node = open(dir.path()).await;
            let before = put(&node, "a", b"before").await;
            let b = put(&node, "b", b"before").await;
            unfinished_write(&node, &[("a", Some(&before)), ("b", Some(&b))]).await;
            let store = &node.inner.store;
            let during = store.put("a", b"during".to_vec(), Condition::None).await;
            let during = during.unwrap();
            laptop_takes_over(&node).await;
            let rec = from_laptop("b");
            let Op::Put { meta: newer, .. } = rec.op.clone() else {
                unreachable!()
            };
            let src = ApplySource::Bytes(vec![]);
            store.apply_put(newer.clone(), src).await.unwrap();
            node.inner.st.lock().await.log.append(rec.clone()).unwrap();
            if old_build {
                let old = br#"{"keys":[["a",false],["b",false]]}"#;
                std::fs::write(node.inner.intent_path(), old).unwrap();
            }
            drop(node);

            let node = open(dir.path()).await;
            assert_handed_over(&node, &before, &during).await;
            let head = node.inner.store.head("b").await.unwrap();
            assert_eq!(head, Some(newer), "old build: {old_build}");
            assert_eq!(node.inner.st.lock().await.log.tail(), rec.pos);
        }
    }

    /// The intent goes only once its change is safe in the outbox, and
    /// trying again does not queue it twice.
    #[tokio::test]
    async fn an_intent_stays_until_its_change_is_queued() {
        let dir = tempfile::tempdir().unwrap();
        let node = open(dir.path()).await;
        let (before, during) = landed_and_lost(&node).await;
        {
            let mut st = node.inner.st.lock().await;
            st.log.append(from_laptop("b")).unwrap();
        }
        let outbox = node.inner.dir.join("outbox");
        std::fs::remove_dir(&outbox).unwrap();
        node.inner.recover_intent().await.unwrap_err();
        assert!(node.inner.intent_path().exists());
        let head = node.inner.store.head("a").await.unwrap();
        assert_eq!(head.as_ref(), Some(&during));

        std::fs::create_dir(&outbox).unwrap();
        // It got as far as the outbox the last time.
        {
            let mut st = node.inner.st.lock().await;
            let op = Op::Put {
                meta: during.clone(),
                prev: Some(before.clone()),
            };
            node.inner.queue_for_owner(&mut st, &op).unwrap();
        }
        node.inner.recover_intent().await.unwrap();
        assert_handed_over(&node, &before, &during).await;
    }

    /// An older build's intent for a key whose records were trimmed: the
    /// head may be the owner's own, so it is offered and does not move.
    #[tokio::test]
    async fn a_head_that_may_not_be_ours_is_offered_and_not_moved() {
        let dir = tempfile::tempdir().unwrap();
        let node = open(dir.path()).await;
        let before = put(&node, "a", b"before").await;
        let head = put(&node, "a", b"now").await;
        laptop_takes_over(&node).await;
        let at = Pos { epoch: 2, seq: 1 };
        node.inner.st.lock().await.log.reset_to(at).unwrap();
        let old = br#"{"keys":[["a",false]]}"#;
        std::fs::write(node.inner.intent_path(), old).unwrap();
        node.inner.recover_intent().await.unwrap();
        assert_eq!(
            node.inner.store.head("a").await.unwrap(),
            Some(head.clone())
        );
        let st = node.inner.st.lock().await;
        let [p] = st.outbox.items() else {
            panic!("one change waits: {:?}", st.outbox.items());
        };
        assert_eq!(p.meta, Some(head));
        assert_eq!(p.base, Some(before.version));
        assert!(!node.inner.intent_path().exists());
    }

    /// The volume went to the laptop and came back during a write. The turn
    /// is over all the same: the laptop may have granted the same lease.
    #[tokio::test]
    async fn a_write_is_not_logged_in_a_later_era_of_the_same_owner() {
        let dir = tempfile::tempdir().unwrap();
        let node = open(dir.path()).await;
        let before = put(&node, "a", b"before").await;
        let tail = node.inner.st.lock().await.log.tail();
        let turn = node.inner.begin_write().await.unwrap().unwrap();
        laptop_takes_over(&node).await;
        takes_over(&node, "studio").await;

        let body = Body::Bytes(b"during".to_vec());
        let w = node
            .inner
            .put_in_turn(&turn, "a", body, Condition::None)
            .await
            .unwrap();
        assert!(matches!(w, Wrote::Moved(_)));
        let e = node
            .inner
            .delete_in_turn(&turn, "a", Condition::None)
            .await
            .unwrap_err();
        assert!(is_not_owner(&e), "{e}");
        let o = node.inner.log_visible(&turn, before.clone()).await;
        assert!(
            matches!(&o, Outcome::Failed { message } if message == NOT_OWNER),
            "{o:?}"
        );
        let head = node.inner.store.head("a").await.unwrap();
        assert_eq!(head, Some(before));
        assert_eq!(node.inner.st.lock().await.log.tail(), tail);
        assert!(!node.inner.intent_path().exists());
        drop(turn);

        // A turn of the new era writes as usual.
        put(&node, "a", b"after").await;
        let tail = node.inner.st.lock().await.log.tail();
        assert_eq!(tail, Pos { epoch: 3, seq: 1 });
    }

    #[tokio::test]
    async fn an_append_recovers_a_leftover_intent_first() {
        let dir = tempfile::tempdir().unwrap();
        let node = open(dir.path()).await;
        let (before, during) = landed_and_lost(&node).await;
        let (link, _laptop) = laptop_link(Chan::Control, vec![]);
        // The new owner writes the same key.
        let rec = from_laptop("a");
        let Op::Put { meta: newer, .. } = rec.op.clone() else {
            unreachable!()
        };
        let recs = vec![RecordW {
            pos: rec.pos,
            op: rec.op,
            at_ms: rec.at_ms,
            body: Some((0, 0)),
        }];
        let m = node.inner.handle_append(&link, 2, recs, vec![]).await;
        assert_eq!(m, Msg::Ack { applied: rec.pos });
        assert_eq!(node.inner.store.head("a").await.unwrap(), Some(newer));
        let st = node.inner.st.lock().await;
        let [p] = st.outbox.items() else {
            panic!("one change waits: {:?}", st.outbox.items());
        };
        assert_eq!(p.meta, Some(during));
        assert_eq!(p.base, Some(before.version));
        assert!(!node.inner.intent_path().exists());
    }

    #[tokio::test]
    async fn a_snapshot_recovers_a_leftover_intent_first() {
        let dir = tempfile::tempdir().unwrap();
        let node = open(dir.path()).await;
        let (before, during) = landed_and_lost(&node).await;
        let (link, _laptop) = laptop_link(Chan::Data, vec![before.clone()]);
        let data = PeerLinks {
            ctl: None,
            data: Some(link.clone()),
        };
        {
            let mut links = node.inner.links.lock().unwrap();
            links.insert("laptop".into(), data);
        }
        let at = Pos { epoch: 2, seq: 1 };
        let m = node.inner.handle_snapshot(&link, at).await;
        assert_eq!(m, Msg::Ack { applied: at });
        assert_handed_over(&node, &before, &during).await;
        assert_eq!(node.inner.st.lock().await.log.tail(), at);
    }

    /// `a` was logged by the studio after the laptop had taken over, and the
    /// crash came before it was handed over: no intent is left.
    async fn logged_and_lost(node: &ReplicaNode) -> (ObjectMeta, ObjectMeta) {
        let before = put(node, "a", b"before").await;
        let base = node.inner.st.lock().await.log.tail();
        let during = put(node, "a", b"during").await;
        takes_over_at(node, "laptop", base).await;
        assert!(!node.inner.intent_path().exists());
        (before, during)
    }

    fn append_of(rec: Record) -> Vec<RecordW> {
        vec![RecordW {
            pos: rec.pos,
            op: rec.op,
            at_ms: rec.at_ms,
            body: Some((0, 0)),
        }]
    }

    async fn tail(node: &ReplicaNode) -> Pos {
        node.inner.st.lock().await.log.tail()
    }

    /// The record leaves the log only once its change is in the outbox.
    #[tokio::test]
    async fn a_divergent_record_stays_in_the_log_until_it_is_queued() {
        let dir = tempfile::tempdir().unwrap();
        let node = open(dir.path()).await;
        let (before, during) = landed_and_lost(&node).await;
        let outbox = node.inner.dir.join("outbox");
        std::fs::remove_dir(&outbox).unwrap();
        let (link, _laptop) = laptop_link(Chan::Control, vec![]);
        let last = Pos { epoch: 1, seq: 2 };
        // The first try logs the write and clears its intent. The next ones
        // find the record alone.
        for _ in 0..2 {
            node.inner.recover_intent().await.unwrap_err();
            assert!(!node.inner.intent_path().exists());
            let recs = append_of(from_laptop("b"));
            let m = node.inner.handle_append(&link, 2, recs, vec![]).await;
            assert!(matches!(m, Msg::Error { .. }), "{m:?}");
            let m = node.inner.handle_snapshot(&link, last).await;
            assert!(matches!(m, Msg::Error { .. }), "{m:?}");
            let head = node.inner.store.head("a").await.unwrap();
            assert_eq!(head.as_ref(), Some(&during));
            let st = node.inner.st.lock().await;
            assert_eq!(st.log.tail(), last);
            assert!(st.log.has(last));
            assert!(st.outbox.is_empty());
        }

        std::fs::create_dir(&outbox).unwrap();
        for _ in 0..2 {
            node.inner.recover_intent().await.unwrap();
            assert_handed_over(&node, &before, &during).await;
            assert_eq!(tail(&node).await, Pos { epoch: 1, seq: 1 });
        }
    }

    /// The disk refuses the shorter log after the change was queued and its
    /// head moved back: the next try finishes, and queues nothing twice.
    #[tokio::test]
    async fn a_failed_cut_is_finished_later() {
        for reopened in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let node = open(dir.path()).await;
            let (before, during) = logged_and_lost(&node).await;
            let in_the_way = node.inner.dir.join("oplog.tmp");
            std::fs::create_dir(&in_the_way).unwrap();
            node.inner.recover_intent().await.unwrap_err();
            assert_handed_over(&node, &before, &during).await;
            assert_eq!(tail(&node).await, Pos { epoch: 1, seq: 2 });

            std::fs::remove_dir(&in_the_way).unwrap();
            let node = if reopened {
                drop(node);
                open(dir.path()).await
            } else {
                node.inner.recover_intent().await.unwrap();
                node
            };
            assert_handed_over(&node, &before, &during).await;
            assert_eq!(tail(&node).await, Pos { epoch: 1, seq: 1 });
        }
    }

    /// Several changes to one key go to the owner oldest first, and the head
    /// goes back past all of them, also from half way.
    #[tokio::test]
    async fn a_chain_of_divergent_records_is_handed_over_in_order() {
        for half_way in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let node = open(dir.path()).await;
            let (before, first) = logged_and_lost(&node).await;
            let store = &node.inner.store;
            let second = store.put("a", b"second".to_vec(), Condition::None).await;
            let second = second.unwrap();
            let rec = Record {
                pos: Pos { epoch: 1, seq: 3 },
                op: Op::Put {
                    meta: second.clone(),
                    prev: Some(first.clone()),
                },
                at_ms: crate::now_ms(),
            };
            node.inner.st.lock().await.log.append(rec.clone()).unwrap();
            if half_way {
                node.inner.rewind(&rec.op).await.unwrap();
            }
            node.inner.recover_intent().await.unwrap();
            assert_eq!(store.head("a").await.unwrap(), Some(before.clone()));
            let st = node.inner.st.lock().await;
            let waiting: Vec<_> = st
                .outbox
                .items()
                .iter()
                .map(|p| (p.meta.clone().unwrap(), p.base.clone().unwrap()))
                .collect();
            let first_version = first.version.clone();
            assert_eq!(waiting, [(first, before.version), (second, first_version)]);
            assert_eq!(st.log.tail(), Pos { epoch: 1, seq: 1 });
        }
    }

    /// A machine that joined by a snapshot past the new era's base has no
    /// records to hand over.
    #[tokio::test]
    async fn a_divergent_snapshot_without_records_does_not_hang() {
        let dir = tempfile::tempdir().unwrap();
        let node = open(dir.path()).await;
        let at = Pos { epoch: 1, seq: 5 };
        node.inner.st.lock().await.log.reset_to(at).unwrap();
        takes_over_at(&node, "laptop", Pos { epoch: 1, seq: 3 }).await;
        tokio::time::timeout(Duration::from_secs(10), node.inner.recover_intent())
            .await
            .expect("it ends")
            .unwrap();
        assert_eq!(tail(&node).await, at);
        assert!(node.inner.st.lock().await.outbox.is_empty());
    }

    /// The new owner's first record arrives before anything else looked at
    /// the divergent tail.
    #[tokio::test]
    async fn an_append_hands_over_a_divergent_tail_first() {
        for key in ["a", "b"] {
            let dir = tempfile::tempdir().unwrap();
            let node = open(dir.path()).await;
            let (before, during) = logged_and_lost(&node).await;
            let (link, _laptop) = laptop_link(Chan::Control, vec![]);
            let rec = from_laptop(key);
            let newer = match &rec.op {
                Op::Put { meta, .. } => meta.clone(),
                op => panic!("{op:?}"),
            };
            let recs = append_of(rec.clone());
            let m = node.inner.handle_append(&link, 2, recs, vec![]).await;
            assert_eq!(m, Msg::Ack { applied: rec.pos });
            let a = if key == "a" { &newer } else { &before };
            let head = node.inner.store.head("a").await.unwrap();
            assert_eq!(head.as_ref(), Some(a));
            let head = node.inner.store.head(key).await.unwrap();
            assert_eq!(head, Some(newer));
            let st = node.inner.st.lock().await;
            assert!(!st.log.has(Pos { epoch: 1, seq: 2 }));
            assert_eq!(st.log.tail(), rec.pos);
            let [p] = st.outbox.items() else {
                panic!("one change waits: {:?}", st.outbox.items());
            };
            assert_eq!(p.meta, Some(during));
            assert_eq!(p.base, Some(before.version));
        }
    }

    #[tokio::test]
    async fn a_snapshot_hands_over_a_divergent_tail_first() {
        let dir = tempfile::tempdir().unwrap();
        let node = open(dir.path()).await;
        let (before, during) = logged_and_lost(&node).await;
        let (link, _laptop) = laptop_link(Chan::Data, vec![before.clone()]);
        let data = PeerLinks {
            ctl: None,
            data: Some(link.clone()),
        };
        {
            let mut links = node.inner.links.lock().unwrap();
            links.insert("laptop".into(), data);
        }
        let at = Pos { epoch: 2, seq: 1 };
        let m = node.inner.handle_snapshot(&link, at).await;
        assert_eq!(m, Msg::Ack { applied: at });
        assert_handed_over(&node, &before, &during).await;
        assert_eq!(tail(&node).await, at);
    }

    /// Opening hands the tail over without an intent, and does not take the
    /// heads that went back for changes made while replication was off.
    #[tokio::test]
    async fn opening_hands_over_a_divergent_tail() {
        for stopped_cleanly in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let node = open(dir.path()).await;
            let (before, during) = logged_and_lost(&node).await;
            if stopped_cleanly {
                node.inner.save_snapshot().await;
            }
            drop(node);
            // The second time, the saved heads are older than the cut.
            for _ in 0..2 {
                let node = open(dir.path()).await;
                assert_handed_over(&node, &before, &during).await;
                assert_eq!(tail(&node).await, Pos { epoch: 1, seq: 1 });
            }
        }
    }

    fn use_for_data(node: &ReplicaNode, link: &Arc<Link>) {
        let data = PeerLinks {
            ctl: None,
            data: Some(link.clone()),
        };
        let mut links = node.inner.links.lock().unwrap();
        links.insert("laptop".into(), data);
    }

    /// The laptop owns the volume and deletes `a` in era 2, as this machine's
    /// log says. Returns the version that was deleted.
    async fn deleted_by_laptop(node: &ReplicaNode) -> ObjectMeta {
        // Empty: a full copy has no bytes to ask for.
        let a = put(node, "a", b"").await;
        laptop_takes_over(node).await;
        let (link, _laptop) = laptop_link(Chan::Control, vec![]);
        let rec = RecordW {
            pos: Pos { epoch: 2, seq: 1 },
            op: Op::Delete {
                key: "a".into(),
                version: FsBackend::new_version(),
                prev: Some(a.clone()),
            },
            at_ms: crate::now_ms(),
            body: None,
        };
        let applied = rec.pos;
        let m = node.inner.handle_append(&link, 2, vec![rec], vec![]).await;
        assert_eq!(m, Msg::Ack { applied });
        a
    }

    /// The laptop starts era 3 without the delete, and its full copy arrives
    /// before word of the era: the copy waits, and the delete is handed over.
    #[tokio::test]
    async fn a_snapshot_waits_for_the_era_it_belongs_to() {
        let dir = tempfile::tempdir().unwrap();
        let node = open(dir.path()).await;
        let a = deleted_by_laptop(&node).await;
        let (link, _laptop) = laptop_link(Chan::Data, vec![a.clone()]);
        use_for_data(&node, &link);
        let had = Pos { epoch: 2, seq: 1 };
        let at = Pos { epoch: 3, seq: 0 };
        let m = node.inner.handle_snapshot(&link, at).await;
        assert_eq!(m, Msg::Behind { applied: had });
        // Nor one from before the delete, which says nothing of an era.
        let m = node.inner.handle_snapshot(&link, Pos { epoch: 1, seq: 1 });
        assert_eq!(m.await, Msg::Behind { applied: had });
        {
            let st = node.inner.st.lock().await;
            assert!(st.log.has(had) && node.inner.copy_complete(&st));
        }
        assert_eq!(node.inner.store.head("a").await.unwrap(), None);

        takes_over_at(&node, "laptop", Pos { epoch: 1, seq: 1 }).await;
        let m = node.inner.handle_snapshot(&link, at).await;
        assert_eq!(m, Msg::Ack { applied: at });
        let st = node.inner.st.lock().await;
        let [p] = st.outbox.items() else {
            panic!("one change waits: {:?}", st.outbox.items());
        };
        assert_eq!((p.key.as_str(), &p.meta), ("a", &None));
        assert_eq!(p.base, Some(a.version));
        assert_eq!(st.log.tail(), at);
    }

    /// Era 3 begins while the files are being compared: the records it leaves
    /// behind are still in the log to be handed over.
    #[tokio::test]
    async fn a_snapshot_does_not_outlive_the_era_it_began_in() {
        let dir = tempfile::tempdir().unwrap();
        let node = open(dir.path()).await;
        let a = deleted_by_laptop(&node).await;
        let (n, heads) = (node.clone(), vec![a.clone()]);
        let (link, _laptop) = laptop_link_with(
            Chan::Data,
            Arc::new(move |link, frame, _| {
                let (node, items) = (n.clone(), heads.clone());
                Box::pin(async move {
                    takes_over_at(&node, "laptop", Pos { epoch: 1, seq: 1 }).await;
                    let at = Pos { epoch: 3, seq: 0 };
                    let done = true;
                    link.reply(frame.id, Msg::Rep(Rep::Heads { items, done, at }), &[])
                        .await;
                })
            }),
        );
        use_for_data(&node, &link);
        let had = Pos { epoch: 2, seq: 1 };
        let m = node.inner.handle_snapshot(&link, had).await;
        assert!(matches!(m, Msg::Error { .. }), "{m:?}");
        {
            let st = node.inner.st.lock().await;
            assert!(st.log.has(had) && !node.inner.copy_complete(&st));
        }
        node.inner.reconcile_eras().await;
        let st = node.inner.st.lock().await;
        let [p] = st.outbox.items() else {
            panic!("one change waits: {:?}", st.outbox.items());
        };
        assert_eq!((p.key.as_str(), &p.meta), ("a", &None));
        assert_eq!(p.base, Some(a.version));
    }

    async fn try_open(dir: &std::path::Path) -> Result<ReplicaNode> {
        let (transport, _) = SimNet::new().join("studio");
        ReplicaNode::open(
            Config::fast(),
            "studio",
            "studio",
            dir,
            FsBackend::new(dir.join("data")),
            Arc::new(transport),
            vec![],
        )
        .await
    }

    fn damage_log(dir: &std::path::Path, gone: bool) {
        let log = dir.join("replica/oplog.jsonl");
        if gone {
            std::fs::remove_file(&log).unwrap();
        } else {
            let mut bytes = std::fs::read(&log).unwrap();
            bytes.extend_from_slice(b"{\"pos\":{\"ep");
            std::fs::write(&log, bytes).unwrap();
        }
    }

    /// A solo owner whose log was cut short or removed cannot order writes in
    /// the old era: its first write starts a new era before writing, reuses
    /// that era across retries, and commits at `(epoch + 1, 1)`.
    #[tokio::test]
    async fn a_lost_log_owner_starts_a_new_era_before_writing() {
        for gone in [false, true] {
            for delete in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let node = open(dir.path()).await;
                put(&node, "a", b"a").await;
                put(&node, "b", b"b").await;
                drop(node);
                damage_log(dir.path(), gone);

                let base = if gone {
                    Pos { epoch: 1, seq: 0 }
                } else {
                    Pos { epoch: 1, seq: 2 }
                };
                let node = open(dir.path()).await;
                {
                    let st = node.inner.st.lock().await;
                    assert_eq!((st.eras.epoch(), st.log.tail()), (1, base));
                    assert!(st.copy.lost_log && st.copy.restart.is_none());
                    assert!(!node.inner.orders_writes(&st));
                }
                let in_the_way = node.inner.dir.join("oplog.tmp");
                std::fs::create_dir(&in_the_way).unwrap();
                let do_write = async || {
                    if delete {
                        node.inner.owner_delete("b", Condition::None).await
                    } else {
                        node.inner
                            .owner_put("c", Body::Bytes(b"c".to_vec()), Condition::None)
                            .await
                            .map(|(_, pos)| pos)
                    }
                };
                for _ in 0..2 {
                    do_write().await.unwrap_err();
                    let st = node.inner.st.lock().await;
                    assert_eq!((st.eras.epoch(), st.log.tail()), (2, base));
                    assert!(st.copy.lost_log && st.copy.restart == Some(2));
                }
                std::fs::remove_dir(&in_the_way).unwrap();
                let pos = do_write().await.unwrap();
                let floor = Pos { epoch: 2, seq: 0 };
                let want = Pos { epoch: 2, seq: 1 };
                assert_eq!(pos, want);
                let st = node.inner.st.lock().await;
                assert_eq!((st.eras.epoch(), st.eras.current().base), (2, base));
                assert_eq!((st.log.floor(), st.log.tail()), (floor, want));
                assert!(!st.copy.lost_log && st.copy.restart.is_none());
                assert!(node.inner.orders_writes(&st));
                drop(st);
                if delete {
                    assert!(node.inner.store.head("b").await.unwrap().is_none());
                } else {
                    assert!(node.inner.store.head("c").await.unwrap().is_some());
                }
            }
        }
    }

    /// Startup intent recovery on an owner with a lost log starts the new era
    /// before committing, and keeps the intent until the new log succeeds.
    #[tokio::test]
    async fn a_lost_log_owner_starts_a_new_era_before_recovering_intent() {
        for gone in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let node = open(dir.path()).await;
            put(&node, "a", b"a").await;
            put(&node, "b", b"b").await;
            unfinished_write(&node, &[("c", None)]).await;
            node.inner
                .store
                .put("c", b"c".to_vec(), Condition::None)
                .await
                .unwrap();
            drop(node);
            damage_log(dir.path(), gone);

            let base = if gone {
                Pos { epoch: 1, seq: 0 }
            } else {
                Pos { epoch: 1, seq: 2 }
            };
            let in_the_way = dir.path().join("replica/oplog.tmp");
            std::fs::create_dir(&in_the_way).unwrap();
            for _ in 0..2 {
                try_open(dir.path()).await.unwrap_err();
                assert!(dir.path().join("replica/intent.json").exists());
            }
            std::fs::remove_dir(&in_the_way).unwrap();

            let node = open(dir.path()).await;
            let floor = Pos { epoch: 2, seq: 0 };
            let want = Pos { epoch: 2, seq: 1 };
            let st = node.inner.st.lock().await;
            assert_eq!((st.eras.epoch(), st.eras.current().base), (2, base));
            assert_eq!((st.log.floor(), st.log.tail()), (floor, want));
            assert!(!st.copy.lost_log && st.copy.restart.is_none());
            assert!(st.outbox.is_empty());
            assert!(!node.inner.intent_path().exists());
            drop(st);
            assert!(node.inner.store.head("c").await.unwrap().is_some());
        }
    }

    /// Startup adoption of unlogged changes on an owner with a lost log starts
    /// the new era before committing them, without minting another era on retry.
    #[tokio::test]
    async fn a_lost_log_owner_starts_a_new_era_before_adopting_unlogged() {
        for gone in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let node = open(dir.path()).await;
            put(&node, "a", b"a").await;
            let base = if gone {
                Pos { epoch: 1, seq: 0 }
            } else {
                Pos { epoch: 1, seq: 1 }
            };
            super::super::migrate::save_snap(&node.inner.dir, &node.inner.store, base)
                .await
                .unwrap();
            node.inner
                .store
                .put("b", b"b".to_vec(), Condition::None)
                .await
                .unwrap();
            drop(node);
            damage_log(dir.path(), gone);

            let in_the_way = dir.path().join("replica/oplog.tmp");
            std::fs::create_dir(&in_the_way).unwrap();
            for _ in 0..2 {
                try_open(dir.path()).await.unwrap_err();
            }
            std::fs::remove_dir(&in_the_way).unwrap();

            let node = open(dir.path()).await;
            let floor = Pos { epoch: 2, seq: 0 };
            let want = Pos { epoch: 2, seq: 1 };
            let st = node.inner.st.lock().await;
            assert_eq!((st.eras.epoch(), st.eras.current().base), (2, base));
            assert_eq!((st.log.floor(), st.log.tail()), (floor, want));
            assert!(!st.copy.lost_log && st.copy.restart.is_none());
            assert!(st.outbox.is_empty());
            drop(st);
            assert!(node.inner.store.head("b").await.unwrap().is_some());
        }
    }

    /// An append from a newer era does not report the log tail of a volume left
    /// behind while `stale_log` is still set.
    #[tokio::test]
    async fn an_append_from_a_later_era_hides_a_stale_log_tail() {
        let dir = tempfile::tempdir().unwrap();
        let node = open(dir.path()).await;
        put(&node, "a", b"a").await;
        laptop_takes_over(&node).await;
        node.inner.st.lock().await.copy.stale_log = true;
        let (link, _laptop) = laptop_link(Chan::Control, vec![]);
        let m = node.inner.handle_append(&link, 3, vec![], vec![]).await;
        assert_eq!(m, Msg::Behind { applied: Pos::ZERO });
    }

    /// Sets up `studio` (owner in era 1) and `laptop` (follower in era 1) with
    /// `a` replicated at `(1, 1)`. Returns both nodes, `a`'s initial metadata,
    /// a control link whose peer is `laptop`, and one whose peer is `studio`.
    async fn pair_with_initial_file(
        studio_dir: &std::path::Path,
        laptop_dir: &std::path::Path,
    ) -> (ReplicaNode, ReplicaNode, ObjectMeta, Arc<Link>, Arc<Link>) {
        let studio = open(studio_dir).await;
        let initial = put(&studio, "a", b"initial").await;
        let (transport, _) = SimNet::new().join("laptop");
        let laptop = ReplicaNode::open(
            Config::fast(),
            "laptop",
            "laptop",
            laptop_dir,
            FsBackend::new(laptop_dir.join("data")),
            Arc::new(transport),
            vec![],
        )
        .await
        .unwrap();
        {
            let mut st = laptop.inner.st.lock().await;
            st.eras.recs[0].owner = "studio".into();
            super::super::node::save_eras(&laptop.inner.dir, &st.eras).unwrap();
        }
        let (from_laptop, from_studio) = laptop_link(Chan::Control, vec![]);
        let rec = RecordW {
            pos: Pos { epoch: 1, seq: 1 },
            op: Op::Put {
                meta: initial.clone(),
                prev: None,
            },
            at_ms: crate::now_ms(),
            body: Some((0, 7)),
        };
        let ack = laptop
            .inner
            .handle_append(&from_studio, 1, vec![rec], b"initial".to_vec())
            .await;
        assert_eq!(
            ack,
            Msg::Ack {
                applied: Pos { epoch: 1, seq: 1 }
            }
        );
        (studio, laptop, initial, from_laptop, from_studio)
    }

    /// Draining a new owner's own outbox after an offline put and delete logs
    /// the delete in era 2 so the returning former owner converges to deleted
    /// instead of keeping its old version forever.
    #[tokio::test]
    async fn draining_own_outbox_logs_delete_after_offline_put() {
        let studio_dir = tempfile::tempdir().unwrap();
        let laptop_dir = tempfile::tempdir().unwrap();
        let (studio, laptop, _initial, from_laptop, _from_studio) =
            pair_with_initial_file(studio_dir.path(), laptop_dir.path()).await;
        laptop
            .inner
            .save_pending_put("a", Body::Bytes(b"offline".to_vec()))
            .await
            .unwrap();
        laptop.inner.save_pending_delete("a").await.unwrap();
        assert_eq!(laptop.inner.store.head("a").await.unwrap(), None);
        assert_eq!(laptop.inner.st.lock().await.outbox.len(), 2);

        takes_over(&laptop, "laptop").await;
        assert!(laptop.inner.drain_own_outbox().await);
        assert!(laptop.inner.st.lock().await.outbox.is_empty());
        assert_eq!(laptop.inner.store.head("a").await.unwrap(), None);

        let era2: Vec<Record> = {
            let st = laptop.inner.st.lock().await;
            assert_eq!(st.log.tail(), Pos { epoch: 2, seq: 2 });
            st.log.range(Pos { epoch: 2, seq: 0 }, st.log.tail())
        };
        assert!(
            matches!(
                era2.last().map(|r| &r.op),
                Some(Op::Delete { key, .. }) if key == "a"
            ),
            "expected era 2 delete, got {era2:?}"
        );

        let mut data = Vec::new();
        let mut recs = Vec::with_capacity(era2.len());
        for r in era2 {
            let body = match &r.op {
                Op::Put { meta, .. } => {
                    let bytes = laptop
                        .inner
                        .store
                        .get(&meta.key, Some(&meta.version))
                        .await
                        .unwrap()
                        .0;
                    let off = data.len() as u64;
                    data.extend_from_slice(&bytes);
                    Some((off, bytes.len() as u64))
                }
                Op::Delete { .. } => None,
            };
            recs.push(RecordW {
                pos: r.pos,
                op: r.op,
                at_ms: r.at_ms,
                body,
            });
        }
        takes_over_at(&studio, "laptop", Pos { epoch: 1, seq: 1 }).await;
        let ack = studio
            .inner
            .handle_append(&from_laptop, 2, recs, data)
            .await;
        assert_eq!(
            ack,
            Msg::Ack {
                applied: Pos { epoch: 2, seq: 2 }
            }
        );
        assert_eq!(studio.inner.store.head("a").await.unwrap(), None);
    }

    /// Draining a new owner's own outbox after an offline put is overlaid by an
    /// incoming delete from the former owner still applies the offline put
    /// instead of silently dropping it.
    #[tokio::test]
    async fn draining_own_outbox_applies_offline_put_after_incoming_delete() {
        let studio_dir = tempfile::tempdir().unwrap();
        let laptop_dir = tempfile::tempdir().unwrap();
        let (_studio, laptop, initial, _from_laptop, from_studio) =
            pair_with_initial_file(studio_dir.path(), laptop_dir.path()).await;
        laptop
            .inner
            .save_pending_put("a", Body::Bytes(b"offline".to_vec()))
            .await
            .unwrap();
        let del = RecordW {
            pos: Pos { epoch: 1, seq: 2 },
            op: Op::Delete {
                key: "a".into(),
                version: FsBackend::new_version(),
                prev: Some(initial),
            },
            at_ms: crate::now_ms(),
            body: None,
        };
        let ack = laptop
            .inner
            .handle_append(&from_studio, 1, vec![del], vec![])
            .await;
        assert_eq!(
            ack,
            Msg::Ack {
                applied: Pos { epoch: 1, seq: 2 }
            }
        );
        assert_eq!(laptop.inner.store.head("a").await.unwrap(), None);
        assert!(laptop.inner.store.versions("a").await.unwrap()[0].deleted);
        assert_eq!(laptop.inner.st.lock().await.outbox.len(), 1);

        takes_over(&laptop, "laptop").await;
        assert!(laptop.inner.drain_own_outbox().await);
        assert!(laptop.inner.st.lock().await.outbox.is_empty());
        assert_eq!(
            laptop.inner.store.get("a", None).await.unwrap().0,
            b"offline"
        );
        let st = laptop.inner.st.lock().await;
        let want = Pos { epoch: 2, seq: 1 };
        assert_eq!(st.log.tail(), want);
        let era2 = st.log.range(Pos { epoch: 2, seq: 0 }, want);
        assert!(
            matches!(
                era2.as_slice(),
                [Record {
                    op: Op::Put { meta, .. },
                    ..
                }] if meta.key == "a"
            ),
            "expected era 2 put, got {era2:?}"
        );
    }

    /// Two changes to one file were saved while the owner was away, and the
    /// first cannot be applied yet: the second waits for it. Alone it would
    /// end up as a conflict copy, or be a delete that the first one undoes.
    #[tokio::test]
    async fn a_later_change_waits_for_an_earlier_one_that_failed() {
        for deleted in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let node = open(dir.path()).await;
            let base = put(&node, "a", b"base").await;
            let (link, _laptop) = laptop_link(Chan::Control, vec![]);
            let data = b"firstsecond";
            let pending = |key: &str, bytes: &[u8], at: (u64, u64), base: &str| {
                let version = FsBackend::new_version();
                Pending {
                    id: crate::new_id(),
                    key: key.into(),
                    meta: Some(ObjectMeta {
                        key: key.into(),
                        size: bytes.len() as u64,
                        etag: crate::sha256_hex(bytes),
                        version: version.clone(),
                        modified_ms: 0,
                    }),
                    base: Some(base.into()),
                    cond: Cond::None,
                    machine: "laptop".into(),
                    name: "laptop".into(),
                    ts_ms: crate::now_ms(),
                    src: Src::Spool {
                        key: key.into(),
                        version,
                    },
                    body: Some(at),
                    overwrite: false,
                }
            };
            let first = pending("a", b"first", (0, 5), &base.version);
            let first_version = first.meta.as_ref().unwrap().version.clone();
            let mut second = pending("a", b"second", (5, 6), &first_version);
            if deleted {
                (second.meta, second.body) = (None, None);
            }
            let other = pending("b", b"second", (5, 6), "gone");
            let submit = async |ops: Vec<Pending>| {
                let m = node.inner.handle_submit(&link, ops, data.to_vec()).await;
                let Msg::Submitted { outcomes } = m else {
                    panic!("{m:?}");
                };
                outcomes
            };
            // Its content does not arrive.
            let mut lost = first.clone();
            lost.body = Some((100, 5));
            let o = submit(vec![lost, second.clone(), other]).await;
            assert!(matches!(o[0], Outcome::Failed { .. }), "{o:?}");
            assert!(matches!(o[1], Outcome::Failed { .. }), "{o:?}");
            assert!(matches!(o[2], Outcome::Applied { .. }), "{o:?}");
            let o = submit(vec![first, second]).await;
            assert!(matches!(o[0], Outcome::Applied { .. }), "{o:?}");
            let store = &node.inner.store;
            if deleted {
                assert!(matches!(o[1], Outcome::Deleted { .. }), "{o:?}");
                assert_eq!(store.head("a").await.unwrap(), None);
            } else {
                assert_eq!(store.get("a", None).await.unwrap().0, b"second");
            }
            let keys = store.list("").await.unwrap();
            assert!(!keys.iter().any(|m| m.key.contains("conflict")), "{keys:?}");
        }
    }

    /// A change to `key` that another machine made and sends in.
    fn sent_in(key: &str, bytes: &[u8], base: Option<&str>, cond: Cond) -> Pending {
        let version = FsBackend::new_version();
        Pending {
            id: crate::new_id(),
            key: key.into(),
            meta: Some(ObjectMeta {
                key: key.into(),
                size: bytes.len() as u64,
                etag: crate::sha256_hex(bytes),
                version: version.clone(),
                modified_ms: 0,
            }),
            base: base.map(Into::into),
            cond,
            machine: "laptop".into(),
            name: "laptop".into(),
            ts_ms: crate::now_ms(),
            src: Src::Spool {
                key: key.into(),
                version,
            },
            body: Some((0, bytes.len() as u64)),
            overwrite: false,
        }
    }

    /// A conditional write is answered by its condition, also when the file
    /// already has the content it carries.
    #[tokio::test]
    async fn a_conditional_change_with_the_content_already_there_gets_its_answer() {
        let dir = tempfile::tempdir().unwrap();
        let node = open(dir.path()).await;
        let head = put(&node, "a", b"same").await;
        let (link, _laptop) = laptop_link(Chan::Control, vec![]);
        let submit = async |cond: Cond| {
            let op = sent_in("a", b"same", None, cond);
            let m = node
                .inner
                .handle_submit(&link, vec![op], b"same".to_vec())
                .await;
            let Msg::Submitted { mut outcomes } = m else {
                panic!("{m:?}");
            };
            outcomes.remove(0)
        };
        let o = submit(Cond::IfNoneMatch).await;
        assert!(matches!(o, Outcome::Precondition { .. }), "{o:?}");
        let o = submit(Cond::IfMatch("other".into())).await;
        assert!(matches!(o, Outcome::Precondition { .. }), "{o:?}");
        let o = submit(Cond::IfMatch(head.etag)).await;
        assert!(matches!(o, Outcome::Applied { .. }), "{o:?}");
        // Without a condition there is nothing to write.
        let o = submit(Cond::None).await;
        assert!(matches!(o, Outcome::Merged), "{o:?}");
    }

    #[tokio::test]
    async fn a_conflicting_change_to_a_file_with_a_long_name_is_kept_as_a_copy() {
        let dir = tempfile::tempdir().unwrap();
        let node = open(dir.path()).await;
        let key = format!("{}.md", "n".repeat(240));
        put(&node, &key, b"ours").await;
        let (link, _laptop) = laptop_link(Chan::Control, vec![]);
        let op = sent_in(&key, b"theirs", Some("gone"), Cond::None);
        let m = node
            .inner
            .handle_submit(&link, vec![op], b"theirs".to_vec())
            .await;
        let Msg::Submitted { outcomes } = m else {
            panic!("{m:?}");
        };
        let [Outcome::Copy { key: copy, .. }] = &outcomes[..] else {
            panic!("{outcomes:?}");
        };
        let store = &node.inner.store;
        assert_eq!(store.get(copy, None).await.unwrap().0, b"theirs");
        assert_eq!(store.get(&key, None).await.unwrap().0, b"ours");
    }
}
