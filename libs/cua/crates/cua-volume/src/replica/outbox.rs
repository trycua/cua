// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Changes this machine saved that the owner has not taken yet.
//!
//! One JSON file per change in `<state>/outbox/`. A change survives a
//! restart; it leaves the outbox only when the owner says what it did with
//! it. The bytes of a pending write are a version in the spool store (or, for
//! the changes a machine hands over when it steps down, a version in its data
//! store), so history is never rewritten.

use std::path::{Path, PathBuf};

use super::node::write_synced;
use super::wire::Pending;
use crate::{Error, Result};

#[derive(Debug)]
pub struct Outbox {
    dir: PathBuf,
    items: Vec<Pending>,
}

impl Outbox {
    pub fn open(state: &Path) -> Result<Outbox> {
        let dir = state.join("outbox");
        std::fs::create_dir_all(&dir)?;
        let mut items = vec![];
        for e in std::fs::read_dir(&dir)? {
            let p = e?.path();
            if p.extension().is_none_or(|x| x != "json") {
                continue;
            }
            let read = std::fs::read(&p).map_err(Error::from);
            match read.and_then(|b| Ok(serde_json::from_slice::<Pending>(&b)?)) {
                Ok(item) => items.push(item),
                // Its bytes are still a version in a store here.
                Err(e) => {
                    tracing::error!(file = %p.display(), error = %e, "replica: a change waiting for the owner cannot be read");
                }
            }
        }
        items.sort_by(|a, b| (a.ts_ms, &a.id).cmp(&(b.ts_ms, &b.id)));
        Ok(Outbox { dir, items })
    }

    fn file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    pub fn add(&mut self, p: Pending) -> Result<()> {
        write_synced(&self.file(&p.id), &serde_json::to_vec(&p)?)?;
        self.items.push(p);
        Ok(())
    }

    pub fn remove(&mut self, id: &str) -> Result<Option<Pending>> {
        let Some(i) = self.items.iter().position(|p| p.id == id) else {
            return Ok(None);
        };
        let p = self.items.remove(i);
        match std::fs::remove_file(self.file(id)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::from(e)),
        }
        Ok(Some(p))
    }

    /// Pending changes of the same writer chain on after `old` (a version
    /// of ours the owner stored as `new`): they now follow `new`.
    pub fn rebase(&mut self, old: &str, new: &str) -> Result<()> {
        for i in 0..self.items.len() {
            if self.items[i].base.as_deref() == Some(old) {
                let mut item = self.items[i].clone();
                item.base = Some(new.to_string());
                write_synced(&self.file(&item.id), &serde_json::to_vec(&item)?)?;
                self.items[i] = item;
            }
        }
        Ok(())
    }

    pub fn items(&self) -> &[Pending] {
        &self.items
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn has_key(&self, key: &str) -> bool {
        self.items.iter().any(|p| p.key == key)
    }

    /// Bytes of the writes waiting (what a status line shows).
    pub fn bytes(&self) -> u64 {
        self.items
            .iter()
            .filter_map(|p| p.meta.as_ref().map(|m| m.size))
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::super::wire::{Cond, Src};
    use super::*;

    /// A crash while a waiting change is rewritten must not cost the change:
    /// its file is replaced whole, never emptied and written again.
    #[test]
    fn a_rebase_replaces_the_file_whole() {
        let dir = tempfile::tempdir().unwrap();
        let mut out = Outbox::open(dir.path()).unwrap();
        out.add(Pending {
            id: "p1".into(),
            key: "a".into(),
            meta: None,
            base: Some("v1".into()),
            src: Src::Spool {
                key: "a".into(),
                version: "v2".into(),
            },
            cond: Cond::None,
            machine: "studio".into(),
            name: "studio".into(),
            ts_ms: 1,
            body: None,
            overwrite: false,
        })
        .unwrap();
        let before = std::fs::read(out.file("p1")).unwrap();
        let old = dir.path().join("old");
        std::fs::hard_link(out.file("p1"), &old).unwrap();
        out.rebase("v1", "v3").unwrap();
        assert_eq!(std::fs::read(&old).unwrap(), before);
        let again = Outbox::open(dir.path()).unwrap();
        assert_eq!(again.items()[0].base.as_deref(), Some("v3"));
    }
}
