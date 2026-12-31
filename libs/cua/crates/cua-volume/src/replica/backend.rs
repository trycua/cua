// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The `Backend` the drive sees: one volume across your machines.
//!
//! Machines that hold a whole copy answer reads from it; a machine that does
//! not (a client, or one still copying) asks one that does, and the block
//! cache sits in front of it.
//! Writes go to the owner, which orders them, logs them and ships them;
//! unconditional writes made while the owner is away are saved and sent
//! when it is back.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::node::Inner;
use super::owner::Body;
use super::roles::Role;
use super::status::Durability;
use super::wire::{MAX_CONTENT, Msg, Rep, Req};
use crate::backend::{Backend, Condition, ObjectMeta, VersionInfo, split_folder};
use crate::fs::check_content;
use crate::{Error, Result};

/// Objects asked for in one page of a long listing.
const LIST_PAGE: usize = 4096;

/// What a machine that holds the volume said to a read.
enum Answer {
    Rep(Rep, Vec<u8>),
    /// It has the answer and cannot send it (too much for one message).
    Unsendable(Error),
}

pub struct ReplicatedBackend {
    inner: Arc<Inner>,
}

impl ReplicatedBackend {
    pub(super) fn new(inner: Arc<Inner>) -> ReplicatedBackend {
        ReplicatedBackend { inner }
    }

    /// Writes and says how many machines hold the result.
    pub async fn put_durable(
        &self,
        key: &str,
        bytes: Vec<u8>,
        cond: Condition,
    ) -> Result<(ObjectMeta, Durability)> {
        self.inner.write_put(key, Body::Bytes(bytes), cond).await
    }

    /// The machines to ask for a read, best first: the owner, then the
    /// other machines that hold a whole copy (one still copying would say
    /// that a file it lacks does not exist).
    async fn read_targets(&self) -> Vec<String> {
        let st = self.inner.st.lock().await;
        let layout = self.inner.layout_locked(&st);
        let owner = st.eras.owner().to_string();
        let mut v = vec![];
        if owner != self.inner.me {
            v.push(owner.clone());
        }
        for r in layout.replicas {
            let whole = st
                .peers
                .get(&r)
                .is_some_and(|p| p.copy_complete == Some(true));
            if r != self.inner.me && r != owner && whole {
                v.push(r);
            }
        }
        v
    }

    async fn ask(&self, req: Req, big: bool) -> Result<(Rep, Vec<u8>)> {
        match self.ask_one(req, big).await? {
            Answer::Rep(r, d) => Ok((r, d)),
            Answer::Unsendable(e) => Err(e),
        }
    }

    async fn ask_one(&self, req: Req, big: bool) -> Result<Answer> {
        let targets = self.read_targets().await;
        let mut last = Error::Backend("no machine that holds the volume can be reached".into());
        for t in targets {
            let link = if big {
                self.inner.data_link(&t).await
            } else {
                self.inner.ctl_link(&t)
            };
            let Some(link) = link else { continue };
            let to = if big {
                self.inner.cfg.data_timeout
            } else {
                self.inner.cfg.call_timeout
            };
            let r = if big {
                link.call_strict(Msg::Req(req.clone()), &[], to).await
            } else {
                link.call(Msg::Req(req.clone()), &[], to).await
            };
            match r {
                Ok((Msg::Rep(Rep::Fail { kind, message }), _)) => {
                    return Err(Rep::into_error(&kind, message));
                }
                Ok((Msg::Rep(r), d)) => return Ok(Answer::Rep(r, d)),
                Ok((Msg::Error { kind, message }, _)) => {
                    return Ok(Answer::Unsendable(Rep::into_error(&kind, message)));
                }
                Ok(_) => last = Error::Backend("unexpected reply".into()),
                Err(e) => last = Error::Backend(e.to_string()),
            }
        }
        Err(last)
    }

    /// Everything under `prefix`, a page at a time: for a listing that does
    /// not fit one answer.
    async fn list_paged(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        let mut out: Vec<ObjectMeta> = vec![];
        // Pages start after a key, and `prefix` itself may be one.
        if !prefix.is_empty() && !prefix.ends_with('/') {
            out.extend(self.head(prefix).await?);
        }
        let mut after = prefix.to_string();
        let mut max = LIST_PAGE;
        loop {
            let req = Req::Heads {
                after_key: after.clone(),
                max,
            };
            let (items, done) = match self.ask_one(req, true).await? {
                Answer::Rep(Rep::Heads { items, done, .. }, _) => (items, done),
                Answer::Unsendable(_) if max > 1 => {
                    max /= 2;
                    continue;
                }
                Answer::Unsendable(e) => return Err(e),
                Answer::Rep(..) => return Err(Error::Backend("unexpected reply".into())),
            };
            let Some(last) = items.last() else {
                return Ok(out);
            };
            if last.key <= after {
                return Err(Error::Backend("the listing does not move on".into()));
            }
            after.clone_from(&last.key);
            let got = items.len();
            let before = out.len();
            out.extend(items.into_iter().take_while(|m| m.key.starts_with(prefix)));
            if done || out.len() - before < got {
                return Ok(out);
            }
        }
    }

    /// Whether this machine answers reads itself. One that is still copying
    /// would say that a file it lacks does not exist.
    fn holds_copy(&self) -> bool {
        self.inner.holds.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl Backend for ReplicatedBackend {
    fn kind(&self) -> &'static str {
        "mesh"
    }

    async fn put(&self, key: &str, bytes: Vec<u8>, cond: Condition) -> Result<ObjectMeta> {
        Ok(self.inner.write_put(key, Body::Bytes(bytes), cond).await?.0)
    }

    async fn put_file(&self, key: &str, file: &Path, cond: Condition) -> Result<ObjectMeta> {
        Ok(self
            .inner
            .write_put(key, Body::File(file.to_path_buf()), cond)
            .await?
            .0)
    }

    async fn put_many(&self, items: Vec<(String, Vec<u8>)>) -> Result<Vec<ObjectMeta>> {
        self.inner.write_many(items).await
    }

    async fn delete(&self, key: &str, cond: Condition) -> Result<()> {
        self.inner.write_delete(key, cond).await.map(|_| ())
    }

    async fn get(&self, key: &str, version: Option<&str>) -> Result<(Vec<u8>, ObjectMeta)> {
        if self.holds_copy() {
            match self.inner.store.get(key, version).await {
                Err(Error::NotFound(_)) if version.is_some() => {}
                r => return r,
            }
        }
        match self
            .ask(
                Req::Get {
                    key: key.to_string(),
                    version: version.map(str::to_string),
                },
                true,
            )
            .await?
        {
            (Rep::Bytes { meta }, bytes) => Ok((bytes, meta)),
            // Too large for one reply.
            (Rep::Head { meta: Some(meta) }, _) => {
                let bytes = self.get_range(key, &meta.version, 0, meta.size).await?;
                check_content(&meta, &bytes)?;
                Ok((bytes, meta))
            }
            _ => Err(Error::Backend("unexpected reply".into())),
        }
    }

    async fn head(&self, key: &str) -> Result<Option<ObjectMeta>> {
        if self.holds_copy() {
            return self.inner.store.head(key).await;
        }
        match self
            .ask(
                Req::Head {
                    key: key.to_string(),
                },
                false,
            )
            .await?
        {
            (Rep::Head { meta }, _) => Ok(meta),
            _ => Err(Error::Backend("unexpected reply".into())),
        }
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        if self.holds_copy() {
            return self.inner.store.list(prefix).await;
        }
        let req = Req::List {
            prefix: prefix.to_string(),
        };
        match self.ask_one(req, true).await? {
            Answer::Rep(Rep::List { items }, _) => Ok(items),
            Answer::Unsendable(_) => self.list_paged(prefix).await,
            Answer::Rep(..) => Err(Error::Backend("unexpected reply".into())),
        }
    }

    async fn list_dir(&self, folder: &str) -> Result<(Vec<ObjectMeta>, Vec<String>)> {
        if self.holds_copy() {
            return self.inner.store.list_dir(folder).await;
        }
        let req = Req::ListDir {
            folder: folder.to_string(),
        };
        match self.ask_one(req, false).await? {
            Answer::Rep(Rep::ListDir { files, folders }, _) => Ok((files, folders)),
            Answer::Unsendable(_) => Ok(split_folder(folder, self.list_paged(folder).await?)),
            Answer::Rep(..) => Err(Error::Backend("unexpected reply".into())),
        }
    }

    async fn versions(&self, key: &str) -> Result<Vec<VersionInfo>> {
        if self.holds_copy() {
            return self.inner.store.versions(key).await;
        }
        match self
            .ask(
                Req::Versions {
                    key: key.to_string(),
                },
                false,
            )
            .await?
        {
            (Rep::Versions { items }, _) => Ok(items),
            _ => Err(Error::Backend("unexpected reply".into())),
        }
    }

    async fn get_range(&self, key: &str, version: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        if self.holds_copy() {
            match self.inner.store.get_range(key, version, offset, len).await {
                Err(Error::NotFound(_)) => {}
                r => return r,
            }
        }
        let mut out = vec![];
        loop {
            let want = (len - out.len() as u64).min(MAX_CONTENT as u64);
            let part = Req::GetRange {
                key: key.to_string(),
                version: version.to_string(),
                offset: offset.saturating_add(out.len() as u64),
                len: want,
            };
            let (Rep::Range, bytes) = self.ask(part, true).await? else {
                return Err(Error::Backend("unexpected reply".into()));
            };
            let got = bytes.len() as u64;
            out.extend_from_slice(&bytes);
            // Short: the end of the object.
            if got != want || out.len() as u64 == len {
                return Ok(out);
            }
        }
    }

    fn keeps_both(&self) -> bool {
        true
    }

    fn remote(&self) -> bool {
        !self.holds_copy()
    }

    fn identity(&self) -> String {
        format!("mesh:{}", self.inner.store.root().display())
    }
}

#[allow(dead_code)]
fn _role(_: Role) {}

#[cfg(test)]
mod tests {
    use super::super::link::{Counters, Link};
    use super::super::node::PeerLinks;
    use super::super::simnet::SimNet;
    use super::super::wire::Chan;
    use super::super::{Config, EraRec, Pos, ReplicaNode};
    use super::*;
    use crate::fs::FsBackend;

    /// Links to a laptop that holds `all` (sorted) and answers as an owner
    /// does. The second value is the laptop's end.
    fn laptop(chan: Chan, all: Arc<Vec<ObjectMeta>>) -> (Arc<Link>, Arc<Link>) {
        let (a, b) = tokio::io::duplex(1 << 20);
        let end = |stream, peer: &str, initiated| {
            let all = all.clone();
            Link::spawn(
                Box::new(stream),
                peer.into(),
                peer.into(),
                chan,
                initiated,
                Arc::new(Counters::default()),
                Arc::new(move |link, frame, _| {
                    let all = all.clone();
                    Box::pin(async move {
                        let under = |p: &str| {
                            let of = all.iter().filter(|m| m.key.starts_with(p));
                            of.cloned().collect::<Vec<_>>()
                        };
                        let rep = match frame.msg {
                            Msg::Req(Req::List { prefix }) => Rep::List {
                                items: under(&prefix),
                            },
                            Msg::Req(Req::ListDir { folder }) => {
                                let (files, folders) = split_folder(&folder, under(&folder));
                                Rep::ListDir { files, folders }
                            }
                            Msg::Req(Req::Head { key }) => Rep::Head {
                                meta: all.iter().find(|m| m.key == key).cloned(),
                            },
                            Msg::Req(Req::Heads { after_key, max }) => {
                                let from = all.partition_point(|m| m.key <= after_key);
                                let items: Vec<_> = all[from..].iter().take(max).cloned().collect();
                                Rep::Heads {
                                    done: items.len() < max,
                                    items,
                                    at: Pos::ZERO,
                                }
                            }
                            other => panic!("{other:?}"),
                        };
                        link.reply(frame.id, Msg::Rep(rep), &[]).await;
                    })
                }),
                |_| {},
            )
        };
        (end(a, "laptop", true), end(b, "studio", false))
    }

    /// A machine without a copy lists a volume whose listing does not fit
    /// one message.
    #[tokio::test]
    async fn a_listing_too_long_for_one_answer_is_read_in_pages() {
        let dir = tempfile::tempdir().unwrap();
        let (transport, _) = SimNet::new().join("studio");
        let node = ReplicaNode::open(
            Config::fast(),
            "studio",
            "studio",
            dir.path(),
            FsBackend::new(dir.path().join("data")),
            Arc::new(transport),
            vec![],
        )
        .await
        .unwrap();
        {
            let mut st = node.inner.st.lock().await;
            let rec = EraRec {
                epoch: st.eras.epoch() + 1,
                owner: "laptop".into(),
                base: Pos::ZERO,
                at_ms: 0,
            };
            assert!(st.eras.adopt(rec));
        }
        node.inner.holds.store(false, Ordering::SeqCst);

        let meta = |key: String| ObjectMeta {
            key,
            size: 1,
            etag: "e".repeat(64),
            version: "v".repeat(40),
            modified_ms: 1,
        };
        // Long keys: a page of the usual size does not fit a message either.
        let pad = "k".repeat(2500);
        let mut all = vec![meta("a/before".into()), meta("big".into())];
        all.extend((0..6000).map(|i| meta(format!("big/{i:05}-{pad}"))));
        all.push(meta("big/sub/one".into()));
        all.push(meta("big/sub/two".into()));
        all.push(meta("z/after".into()));
        let all = Arc::new(all);
        let (ctl, _a) = laptop(Chan::Control, all.clone());
        let (data, _b) = laptop(Chan::Data, all.clone());
        node.inner.links.lock().unwrap().insert(
            "laptop".into(),
            PeerLinks {
                ctl: Some(ctl),
                data: Some(data),
            },
        );

        let b = ReplicatedBackend::new(node.inner.clone());
        assert_eq!(b.list("").await.unwrap(), *all);
        assert_eq!(b.list("big").await.unwrap(), all[1..all.len() - 1]);
        assert_eq!(b.list("big/").await.unwrap(), all[2..all.len() - 1]);
        assert_eq!(b.list("z/").await.unwrap(), all[all.len() - 1..]);
        let (files, folders) = b.list_dir("big/").await.unwrap();
        assert_eq!(files, all[2..all.len() - 3]);
        assert_eq!(folders, ["big/sub/"]);
    }
}
