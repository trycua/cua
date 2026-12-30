// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The replication log: what the owner did, in order.
//!
//! One JSON object per line in `oplog.jsonl`. Every machine that holds a
//! copy keeps the records it applied (the owner the ones it made), so any
//! of them can become the owner and replay history to the others. A record
//! carries the previous head of its key (`prev`), so a machine that finds
//! itself on the wrong side of a takeover can move its heads back without
//! losing a version.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::era::Pos;
use super::node::{replace_file, sync_parent};
use crate::backend::ObjectMeta;
use crate::{Error, Result};

/// What happened to one key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// `meta` became the head of its key.
    Put {
        meta: ObjectMeta,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prev: Option<ObjectMeta>,
    },
    /// `key` was deleted (a marker with `version`).
    Delete {
        key: String,
        version: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prev: Option<ObjectMeta>,
    },
}

impl Op {
    pub fn key(&self) -> &str {
        match self {
            Op::Put { meta, .. } => &meta.key,
            Op::Delete { key, .. } => key,
        }
    }

    pub fn prev(&self) -> Option<&ObjectMeta> {
        match self {
            Op::Put { prev, .. } | Op::Delete { prev, .. } => prev.as_ref(),
        }
    }
}

/// One log entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub pos: Pos,
    pub op: Op,
    /// Wall time at the owner (display only).
    #[serde(default)]
    pub at_ms: u64,
}

#[derive(Serialize, Deserialize)]
struct Header {
    floor: Pos,
}

/// What [`OpLog::open`] found on the disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Found {
    /// Every line is whole.
    Whole,
    /// The last line has no end: the machine stopped while appending it.
    Torn,
    /// There was no log, or nothing whole in it.
    Missing,
}

/// Whether a record at `next` can come right after `prev`: in the same era
/// nothing is missing between them.
fn follows(prev: Pos, next: Pos) -> bool {
    next > prev && (next.epoch != prev.epoch || next.seq == prev.seq + 1)
}

/// The log on disk plus the records kept in memory.
#[derive(Debug)]
pub struct OpLog {
    path: PathBuf,
    recs: Vec<Record>,
    keep: usize,
    /// Everything at or before this position is gone (trimmed, or the
    /// machine joined by snapshot): a replica behind it needs a snapshot.
    floor: Pos,
    found: Found,
    /// Bytes of the file that hold whole records.
    good_len: u64,
    /// The file may hold more than `good_len` (part of a line). Nothing is
    /// written after it until it is cut off.
    dirty: bool,
    /// The file was replaced, and may not stay so through a power cut. What
    /// it holds is not relied on until it is written again.
    unsettled: bool,
    /// Tests: the next append fails after this many bytes.
    #[cfg(test)]
    fail_append_after: Option<usize>,
    /// Tests: cutting off a partial line fails.
    #[cfg(test)]
    fail_repair: bool,
    /// Tests: the next replaced file cannot be made to last.
    #[cfg(test)]
    fail_settle: bool,
}

impl OpLog {
    /// Reads `dir/oplog.jsonl` without changing it. A last line without its
    /// end (a crash while appending: nobody was told of that record) is
    /// ignored and cut off by the first write or [`OpLog::repair`]. A log
    /// that cannot be read, or is damaged anywhere else, is an error: going
    /// on without its records would give their positions to other writes.
    pub fn open(dir: &Path, keep: usize) -> Result<OpLog> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join("oplog.jsonl");
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(e) => {
                return Err(Error::Backend(format!(
                    "the replication log ({}) cannot be read: {e}",
                    path.display()
                )));
            }
        };
        let good_len = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        let damaged = |n: usize, why: String| {
            Error::Backend(format!(
                "the replication log ({}) is damaged at line {}: {why}",
                path.display(),
                n + 1
            ))
        };
        let mut recs: Vec<Record> = vec![];
        let mut floor = Pos::ZERO;
        let lines = bytes[..good_len].split_inclusive(|b| *b == b'\n');
        for (n, line) in lines.enumerate() {
            if n == 0
                && let Ok(h) = serde_json::from_slice::<Header>(line)
            {
                floor = h.floor;
                continue;
            }
            let r: Record = serde_json::from_slice(line).map_err(|e| damaged(n, e.to_string()))?;
            let prev = recs.last().map_or(floor, |r| r.pos);
            if !follows(prev, r.pos) {
                return Err(damaged(n, format!("{} does not follow {prev}", r.pos)));
            }
            recs.push(r);
        }
        let found = if good_len == 0 {
            Found::Missing
        } else if good_len < bytes.len() {
            Found::Torn
        } else {
            Found::Whole
        };
        Ok(OpLog {
            path,
            recs,
            keep,
            floor,
            found,
            good_len: good_len as u64,
            dirty: found == Found::Torn,
            unsettled: false,
            #[cfg(test)]
            fail_append_after: None,
            #[cfg(test)]
            fail_repair: false,
            #[cfg(test)]
            fail_settle: false,
        })
    }

    /// What the disk held when the log was opened.
    pub fn found(&self) -> Found {
        self.found
    }

    /// Makes the file hold exactly the whole records: creates it, or cuts
    /// off what a failed or interrupted append left.
    pub fn repair(&mut self) -> Result<()> {
        if self.good_len == 0 || self.unsettled {
            return self.rewrite();
        }
        if !self.dirty {
            return Ok(());
        }
        #[cfg(test)]
        if self.fail_repair {
            return Err(Error::Backend("the test keeps the partial line".into()));
        }
        cua_home::guard_write(&self.path)?;
        let f = std::fs::OpenOptions::new().write(true).open(&self.path)?;
        f.set_len(self.good_len)?;
        f.sync_all()?;
        self.dirty = false;
        Ok(())
    }

    fn rewrite(&mut self) -> Result<()> {
        let mut out = Vec::new();
        serde_json::to_writer(&mut out, &Header { floor: self.floor })?;
        out.push(b'\n');
        for r in &self.recs {
            serde_json::to_writer(&mut out, r)?;
            out.push(b'\n');
        }
        replace_file(&self.path, &out)?;
        // From here on the file is the new one. If that cannot be made to
        // last, the caller goes back to the records it had, and they are
        // written again before anything else is.
        self.good_len = out.len() as u64;
        self.dirty = false;
        self.unsettled = true;
        #[cfg(test)]
        if std::mem::take(&mut self.fail_settle) {
            return Err(Error::Backend("the test does not let it last".into()));
        }
        sync_parent(&self.path)?;
        self.unsettled = false;
        Ok(())
    }

    /// Adds `bytes` (whole lines) to the file, or leaves it as it was. While
    /// a partial line cannot be cut off, every write is refused.
    fn write_lines(&mut self, bytes: &[u8]) -> Result<()> {
        self.repair()?;
        cua_home::guard_write(&self.path)?;
        let mut f = std::fs::OpenOptions::new().append(true).open(&self.path)?;
        self.dirty = true;
        if let Err(e) = self.write_synced(&mut f, bytes) {
            drop(f);
            if let Err(r) = self.repair() {
                tracing::warn!(error = %r, "replica: a failed log append could not be undone; the log takes no writes until it is");
            }
            return Err(e.into());
        }
        self.good_len += bytes.len() as u64;
        self.dirty = false;
        Ok(())
    }

    fn write_synced(&mut self, f: &mut std::fs::File, bytes: &[u8]) -> std::io::Result<()> {
        #[cfg(test)]
        if let Some(n) = self.fail_append_after.take() {
            f.write_all(&bytes[..n])?;
            return Err(std::io::Error::other("No space left on device"));
        }
        f.write_all(bytes)?;
        f.sync_all()
    }

    /// Forgets the oldest records of a log that grew past twice `keep`. The
    /// records just added are safe either way, so a disk that refuses the
    /// shorter log only delays it.
    fn trim(&mut self) {
        if self.recs.len() <= self.keep.saturating_mul(2) {
            return;
        }
        let kept = self.recs.split_off(self.recs.len() - self.keep);
        let mut old = std::mem::replace(&mut self.recs, kept);
        let floor = self.floor;
        if let Some(last) = old.last() {
            self.floor = last.pos;
        }
        if let Err(e) = self.rewrite() {
            tracing::warn!(error = %e, "replica: the log could not be trimmed yet");
            old.append(&mut self.recs);
            self.recs = old;
            self.floor = floor;
        }
    }

    /// The newest record's position (zero when empty).
    pub fn tail(&self) -> Pos {
        self.recs.last().map_or(self.floor, |r| r.pos)
    }

    /// Starts an empty log at `pos` (a machine that joined by snapshot has
    /// no records before it).
    pub fn reset_to(&mut self, pos: Pos) -> Result<()> {
        let recs = std::mem::take(&mut self.recs);
        let floor = std::mem::replace(&mut self.floor, pos);
        self.rewrite().inspect_err(|_| {
            self.recs = recs;
            self.floor = floor;
        })
    }

    /// Everything at or before this position is gone from the log.
    pub fn floor(&self) -> Pos {
        self.floor
    }

    /// Wall time of the newest record (what it recorded as `at_ms`).
    pub fn newest_at_ms(&self) -> Option<u64> {
        self.recs.iter().map(|r| r.at_ms).max()
    }

    /// The oldest record kept.
    pub fn head(&self) -> Option<Pos> {
        self.recs.first().map(|r| r.pos)
    }

    pub fn len(&self) -> usize {
        self.recs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.recs.is_empty()
    }

    /// Appends `rec` (its position must be after the tail) and makes it
    /// durable.
    pub fn append(&mut self, rec: Record) -> Result<()> {
        self.append_batch(vec![rec])
    }

    /// Appends many records with one disk barrier (a batch of writes). All
    /// of them are in the log, or none.
    pub fn append_batch(&mut self, recs: Vec<Record>) -> Result<()> {
        if recs.is_empty() {
            return Ok(());
        }
        let mut prev = self.tail();
        let mut bytes = Vec::new();
        for r in &recs {
            if !follows(prev, r.pos) {
                return Err(Error::Backend(format!(
                    "oplog: {} does not follow {prev}",
                    r.pos
                )));
            }
            prev = r.pos;
            serde_json::to_writer(&mut bytes, r)?;
            bytes.push(b'\n');
        }
        self.write_lines(&bytes)?;
        self.recs.extend(recs);
        self.trim();
        Ok(())
    }

    /// Records after `pos`, at most `max`. `None` when the log no longer
    /// reaches back to `pos` (the caller sends a snapshot instead).
    pub fn after(&self, pos: Pos, max: usize) -> Option<Vec<Record>> {
        if pos < self.floor {
            return None;
        }
        let i = self.recs.partition_point(|r| r.pos <= pos);
        Some(self.recs[i..].iter().take(max).cloned().collect())
    }

    /// Records in `(after, up_to]`.
    pub fn range(&self, after: Pos, up_to: Pos) -> Vec<Record> {
        self.recs
            .iter()
            .filter(|r| r.pos > after && r.pos <= up_to)
            .cloned()
            .collect()
    }

    /// Drops every record after `keep` and returns them (newest first):
    /// the divergent tail. They stay when the disk refuses.
    pub fn cut_after(&mut self, keep: Pos) -> Result<Vec<Record>> {
        let i = self.recs.partition_point(|r| r.pos <= keep);
        let mut tail = self.recs.split_off(i);
        if !tail.is_empty()
            && let Err(e) = self.rewrite()
        {
            self.recs.append(&mut tail);
            return Err(e);
        }
        tail.reverse();
        Ok(tail)
    }

    /// Whether this log was ever at `pos`, as far as it reaches back. A
    /// position whose record was cut is not one of its own.
    pub fn passed(&self, pos: Pos) -> bool {
        pos == self.floor || self.has(pos)
    }

    /// Whether the record at `pos` is held.
    pub fn has(&self, pos: Pos) -> bool {
        self.recs.binary_search_by(|r| r.pos.cmp(&pos)).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(epoch: u64, seq: u64, key: &str) -> Record {
        Record {
            pos: Pos { epoch, seq },
            op: Op::Put {
                meta: ObjectMeta {
                    key: key.into(),
                    size: 1,
                    etag: "e".into(),
                    version: format!("v{epoch}.{seq}"),
                    modified_ms: 0,
                },
                prev: None,
            },
            at_ms: 0,
        }
    }

    #[test]
    fn append_replay_cut_and_reopen() {
        let d = tempfile::tempdir().unwrap();
        let mut l = OpLog::open(d.path(), 100).unwrap();
        for s in 1..=5 {
            l.append(put(1, s, &format!("k{s}"))).unwrap();
        }
        assert!(l.append(put(1, 5, "dup")).is_err());
        assert_eq!(l.tail(), Pos { epoch: 1, seq: 5 });
        assert_eq!(l.after(Pos { epoch: 1, seq: 3 }, 10).unwrap().len(), 2);
        assert_eq!(l.after(Pos::ZERO, 10).unwrap().len(), 5);
        let tail = l.cut_after(Pos { epoch: 1, seq: 3 }).unwrap();
        assert_eq!(tail.len(), 2);
        assert_eq!(tail[0].pos.seq, 5, "newest first");
        l.append(put(2, 1, "later")).unwrap();
        let again = OpLog::open(d.path(), 100).unwrap();
        assert_eq!(again.tail(), Pos { epoch: 2, seq: 1 });
        assert_eq!(again.len(), 4);
    }

    #[test]
    fn a_torn_last_line_is_dropped_and_trimming_asks_for_a_snapshot() {
        let d = tempfile::tempdir().unwrap();
        {
            let mut l = OpLog::open(d.path(), 4).unwrap();
            for s in 1..=3 {
                l.append(put(1, s, "k")).unwrap();
            }
        }
        let p = d.path().join("oplog.jsonl");
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(b"{\"pos\":{\"epoch\":1,\"se").unwrap();
        let mut l = OpLog::open(d.path(), 4).unwrap();
        assert_eq!(l.len(), 3);
        for s in 4..=20 {
            l.append(put(1, s, "k")).unwrap();
        }
        // The log kept only the newest; a new replica needs a snapshot.
        assert!(l.after(Pos::ZERO, 10).is_none());
        let head = l.head().unwrap();
        assert!(l.after(head, 100).is_some());
        assert!(l.after(Pos { epoch: 1, seq: 1 }, 100).is_none());
    }

    fn at(seq: u64) -> Pos {
        Pos { epoch: 1, seq }
    }

    /// Damage before the end is not a crash while appending: the records
    /// after it were acknowledged, and other machines may hold them.
    #[test]
    fn damage_before_the_last_line_is_an_error_and_the_file_is_kept() {
        let whole = |n: u64| {
            let d = tempfile::tempdir().unwrap();
            let mut l = OpLog::open(d.path(), 100).unwrap();
            for s in 1..=n {
                l.append(put(1, s, "k")).unwrap();
            }
            let text = std::fs::read_to_string(d.path().join("oplog.jsonl")).unwrap();
            (d, text)
        };
        let damages: [fn(&str) -> String; 5] = [
            // What a failed append followed by a good one used to leave.
            |t| {
                t.replacen(
                    "{\"pos\":{\"epoch\":1,\"seq\":2}",
                    "{\"pos\":{\"ep{\"pos\"",
                    1,
                )
            },
            |t| t.replacen("\"seq\":3", "\"seq\":1", 1),
            // A whole line is gone from the middle.
            |t| {
                let lines = t.split_inclusive('\n');
                lines.filter(|l| !l.contains("\"seq\":2")).collect()
            },
            |t| t.replacen("\"floor\"", "\"flo", 1),
            |t| format!("{t}not a record\n"),
        ];
        for damage in damages {
            let (d, text) = whole(4);
            let path = d.path().join("oplog.jsonl");
            let bad = damage(&text);
            assert_ne!(bad, text);
            std::fs::write(&path, &bad).unwrap();
            let e = OpLog::open(d.path(), 100).unwrap_err();
            assert!(e.to_string().contains("damaged at line"), "{e}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), bad);
        }
    }

    #[test]
    fn a_log_that_cannot_be_read_is_not_an_empty_one() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("oplog.jsonl")).unwrap();
        let e = OpLog::open(d.path(), 100).unwrap_err();
        assert!(e.to_string().contains("cannot be read"), "{e}");
    }

    #[test]
    fn opening_says_what_was_there() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("oplog.jsonl");
        let mut l = OpLog::open(d.path(), 100).unwrap();
        assert_eq!(l.found(), Found::Missing);
        l.append(put(1, 1, "k")).unwrap();
        assert_eq!(OpLog::open(d.path(), 100).unwrap().found(), Found::Whole);
        // Whole but for its end: nobody was told of this record.
        let mut text = std::fs::read(&path).unwrap();
        serde_json::to_writer(&mut text, &put(1, 2, "k")).unwrap();
        std::fs::write(&path, &text).unwrap();
        let mut l = OpLog::open(d.path(), 100).unwrap();
        assert_eq!((l.found(), l.tail()), (Found::Torn, at(1)));
        l.repair().unwrap();
        assert_eq!(OpLog::open(d.path(), 100).unwrap().found(), Found::Whole);
        std::fs::write(&path, b"").unwrap();
        assert_eq!(OpLog::open(d.path(), 100).unwrap().found(), Found::Missing);
    }

    /// The disk fills in the middle of a line: the line goes, and what is
    /// written later is still there after a restart.
    #[test]
    fn a_failed_append_leaves_nothing_behind() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("oplog.jsonl");
        let mut l = OpLog::open(d.path(), 100).unwrap();
        l.append(put(1, 1, "k")).unwrap();
        let before = std::fs::read(&path).unwrap();
        l.fail_append_after = Some(20);
        l.append(put(1, 2, "lost")).unwrap_err();
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(l.tail(), at(1));
        // A batch is all or nothing, also when some of its lines got there.
        l.fail_append_after = Some(before.len() + 20);
        l.append_batch((2..=9).map(|s| put(1, s, "lost")).collect())
            .unwrap_err();
        assert_eq!(std::fs::read(&path).unwrap(), before);
        l.append(put(1, 2, "kept")).unwrap();
        l.append(put(1, 3, "kept")).unwrap();
        let l = OpLog::open(d.path(), 100).unwrap();
        assert_eq!((l.len(), l.tail()), (3, at(3)));
        assert_eq!(l.recs[1].op.key(), "kept");
    }

    /// Nothing is written after a partial line that could not be cut off.
    #[test]
    fn a_partial_line_that_stays_stops_the_log() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("oplog.jsonl");
        let mut l = OpLog::open(d.path(), 100).unwrap();
        l.append(put(1, 1, "k")).unwrap();
        l.fail_append_after = Some(20);
        l.fail_repair = true;
        l.append(put(1, 2, "lost")).unwrap_err();
        let stuck = std::fs::read(&path).unwrap();
        for _ in 0..2 {
            l.append(put(1, 2, "refused")).unwrap_err();
            assert_eq!(std::fs::read(&path).unwrap(), stuck);
        }
        assert_eq!(l.tail(), at(1));
        l.fail_repair = false;
        l.append(put(1, 2, "kept")).unwrap();
        let l = OpLog::open(d.path(), 100).unwrap();
        assert_eq!((l.found(), l.tail()), (Found::Whole, at(2)));
    }

    /// The record is safe when only forgetting old ones fails.
    #[test]
    fn a_log_that_cannot_be_trimmed_keeps_everything() {
        let d = tempfile::tempdir().unwrap();
        let in_the_way = d.path().join("oplog.tmp");
        let mut l = OpLog::open(d.path(), 2).unwrap();
        l.repair().unwrap();
        std::fs::create_dir(&in_the_way).unwrap();
        for s in 1..=6 {
            l.append(put(1, s, "k")).unwrap();
        }
        assert_eq!((l.len(), l.floor()), (6, Pos::ZERO));
        l.reset_to(at(9)).unwrap_err();
        assert_eq!((l.len(), l.tail()), (6, at(6)));
        std::fs::remove_dir(&in_the_way).unwrap();
        l.append(put(1, 7, "k")).unwrap();
        assert_eq!((l.len(), l.floor()), (2, at(5)));
    }

    /// A replaced file that may not last is written again, with what the
    /// memory holds, before anything is added to it.
    #[test]
    fn a_replaced_log_that_may_not_last_is_written_again() {
        let d = tempfile::tempdir().unwrap();
        let mut l = OpLog::open(d.path(), 100).unwrap();
        for s in 1..=3 {
            l.append(put(1, s, "k")).unwrap();
        }
        l.fail_settle = true;
        l.reset_to(at(9)).unwrap_err();
        assert_eq!((l.len(), l.tail()), (3, at(3)));
        l.append(put(1, 4, "k")).unwrap();
        l.fail_settle = true;
        l.cut_after(at(1)).unwrap_err();
        l.append(put(1, 5, "k")).unwrap();
        let l = OpLog::open(d.path(), 100).unwrap();
        assert_eq!((l.len(), l.tail(), l.floor()), (5, at(5), Pos::ZERO));
    }

    #[test]
    fn a_record_that_leaves_a_gap_is_not_added() {
        let d = tempfile::tempdir().unwrap();
        let mut l = OpLog::open(d.path(), 100).unwrap();
        l.append(put(1, 1, "k")).unwrap();
        l.append(put(1, 3, "k")).unwrap_err();
        l.append_batch(vec![put(1, 2, "k"), put(1, 4, "k")])
            .unwrap_err();
        l.append(put(2, 1, "k")).unwrap();
        assert_eq!(l.len(), 2);
    }
}
