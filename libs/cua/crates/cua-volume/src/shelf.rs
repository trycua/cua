// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A store in memory, for tests that need many writes or things to go wrong.
//! It has no versions, as a bucket with versioning off.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};

use crate::backend::{Backend, Condition, ObjectMeta, VersionInfo};
use crate::{Error, Result, sha256_hex};

#[derive(Default)]
pub(crate) struct Shelf {
    objects: Mutex<BTreeMap<String, Vec<u8>>>,
    /// The next write finds this content there, put by someone else.
    pub first: Mutex<Option<Vec<u8>>>,
    /// The next write is followed by this one (a key and its content), by
    /// someone else.
    pub after: Mutex<Option<(String, Vec<u8>)>>,
    /// Whether [`Backend::keeps_both`].
    pub both: AtomicBool,
    /// Writes and deletes that fail from now on.
    pub refuse: AtomicU64,
    /// Every write to this key fails, and is counted in `refused`.
    pub refuse_key: Mutex<Option<String>>,
    pub refused: AtomicU64,
    /// How long a write or a delete takes.
    pub slow_ms: AtomicU64,
    /// Nothing can be read past this offset (0: everything can).
    pub cut: AtomicU64,
}

impl Shelf {
    fn meta(key: &str, bytes: &[u8]) -> ObjectMeta {
        ObjectMeta {
            key: key.into(),
            size: bytes.len() as u64,
            etag: sha256_hex(bytes),
            version: String::new(),
            modified_ms: 0,
        }
    }

    async fn work(&self) -> Result<()> {
        let slow = self.slow_ms.load(SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(slow)).await;
        let one_less = |n: u64| n.checked_sub(1);
        match self.refuse.fetch_update(SeqCst, SeqCst, one_less) {
            Ok(_) => Err(Error::Backend("the store said no".into())),
            Err(_) => Ok(()),
        }
    }
}

#[async_trait::async_trait]
impl Backend for Shelf {
    fn kind(&self) -> &'static str {
        "shelf"
    }

    async fn put(&self, key: &str, bytes: Vec<u8>, cond: Condition) -> Result<ObjectMeta> {
        self.work().await?;
        if self.refuse_key.lock().unwrap().as_deref() == Some(key) {
            self.refused.fetch_add(1, SeqCst);
            return Err(Error::Backend("the store refuses this file".into()));
        }
        let mut objects = self.objects.lock().unwrap();
        if let Some(theirs) = self.first.lock().unwrap().take() {
            objects.insert(key.into(), theirs);
        }
        let there = objects.get(key).map(|b| sha256_hex(b));
        let holds = match cond {
            Condition::None => true,
            Condition::IfNoneMatch => there.is_none(),
            Condition::IfMatch(etag) => there == Some(etag),
        };
        if !holds {
            return Err(Error::Precondition(key.into()));
        }
        let meta = Shelf::meta(key, &bytes);
        objects.insert(key.into(), bytes);
        if let Some((key, theirs)) = self.after.lock().unwrap().take() {
            objects.insert(key, theirs);
        }
        Ok(meta)
    }

    async fn get(&self, key: &str, _: Option<&str>) -> Result<(Vec<u8>, ObjectMeta)> {
        let found = self.objects.lock().unwrap().get(key).cloned();
        let bytes = found.ok_or_else(|| Error::NotFound(key.into()))?;
        let meta = Shelf::meta(key, &bytes);
        Ok((bytes, meta))
    }

    async fn head(&self, key: &str) -> Result<Option<ObjectMeta>> {
        Ok(self.get(key, None).await.ok().map(|(_, m)| m))
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        let objects = self.objects.lock().unwrap();
        let found = objects.iter().filter(|(k, _)| k.starts_with(prefix));
        Ok(found.map(|(k, b)| Shelf::meta(k, b)).collect())
    }

    async fn delete(&self, key: &str, cond: Condition) -> Result<()> {
        self.work().await?;
        let mut objects = self.objects.lock().unwrap();
        let there = objects.get(key).map(|b| sha256_hex(b));
        match (cond, there) {
            (_, None) => return Err(Error::NotFound(key.into())),
            (Condition::IfMatch(etag), Some(there)) if etag != there => {
                return Err(Error::Precondition(key.into()));
            }
            _ => objects.remove(key),
        };
        Ok(())
    }

    fn keeps_both(&self) -> bool {
        self.both.load(SeqCst)
    }

    async fn versions(&self, _: &str) -> Result<Vec<VersionInfo>> {
        Ok(vec![])
    }

    async fn get_range(&self, key: &str, _: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        let (mut bytes, _) = self.get(key, None).await?;
        let cut = self.cut.load(SeqCst) as usize;
        if cut > 0 {
            bytes.truncate(cut);
        }
        let start = (offset as usize).min(bytes.len());
        let end = start.saturating_add(len as usize).min(bytes.len());
        Ok(bytes[start..end].to_vec())
    }
}
