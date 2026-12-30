// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Checks a LevelDB directory before the library parses it.
//!
//! The library trusts what it reads once a checksum matches: a length in a
//! crafted or damaged file becomes a slice index (a panic), an allocation (an
//! abort nothing can catch) or an offset that wraps around (a loop without
//! end). This walks the same files the library is about to read, in the same
//! order, and refuses the store unless every length, offset and key is one
//! LevelDB writes. A log or manifest that ends in a torn record is what a
//! crash leaves behind: it is read up to there, as LevelDB does.
//!
//! Messages name the file and the rule, never a key or a value.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufReader, Read, Seek as _, SeekFrom};
use std::path::Path;

use crate::env::open_regular;

type Checked<T> = std::result::Result<T, String>;

pub(crate) const LEVELS: usize = 7;
/// File numbers and sequence numbers past this are not LevelDB's (it packs a
/// sequence into 56 bits), and leave room to count on without overflow.
const MAX_NUMBER: u64 = 1 << 48;
const LOG_BLOCK: usize = 32 * 1024;
const LOG_HEADER: usize = 7;
const BATCH_HEADER: usize = 12;
const FOOTER: usize = 48;
const TABLE_MAGIC: [u8; 8] = [0x57, 0xfb, 0x80, 0x8b, 0x24, 0x75, 0x47, 0xdb];
/// Compression type and checksum after each block.
const BLOCK_TRAILER: usize = 5;
const FILTER_NAME: &[u8] = b"filter.leveldb.BuiltinBloomFilter2";
const FILTER_BASE_LG: u8 = 11;
/// The most one compressed block may expand to. A block closes after the
/// value that fills it, and a site's whole quota is 10 MiB.
const MAX_BLOCK_BYTES: usize = 64 * 1024 * 1024;
/// The most the tables may hold once decompressed and with every key written
/// out (keys share prefixes on disk).
const MAX_EXPANDED_BYTES: u64 = 1024 * 1024 * 1024;

fn bad<T>(what: impl std::fmt::Display) -> Checked<T> {
    Err(format!("damaged files: {what}"))
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from(u32_at(b, at)) | u64::from(u32_at(b, at + 4)) << 32
}

/// Reads LevelDB's varints and length-prefixed strings, never past the end.
struct Cursor<'a>(&'a [u8]);

impl<'a> Cursor<'a> {
    fn varint(&mut self) -> Option<u64> {
        let mut n = 0u64;
        for (i, b) in self.0.iter().take(10).enumerate() {
            let part = u64::from(b & 0x7f);
            // The tenth byte holds the 64th bit alone.
            if i == 9 && part > 1 {
                return None;
            }
            n |= part << (7 * i);
            if b & 0x80 == 0 {
                self.0 = &self.0[i + 1..];
                return Some(n);
            }
        }
        None
    }

    fn take(&mut self, n: u64) -> Option<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(usize::try_from(n).ok()?)?;
        self.0 = rest;
        Some(head)
    }

    fn string(&mut self) -> Option<&'a [u8]> {
        let n = self.varint()?;
        self.take(n)
    }

    /// A key with its 8-byte tag.
    fn internal_key(&mut self) -> Option<&'a [u8]> {
        self.string().filter(|k| k.len() >= 8)
    }

    fn number(&mut self) -> Option<u64> {
        self.varint().filter(|n| *n <= MAX_NUMBER)
    }

    fn level(&mut self) -> Option<usize> {
        let n = usize::try_from(self.varint()?).ok()?;
        (n < LEVELS).then_some(n)
    }
}

/// LevelDB's order of internal keys: by key, then newest first.
fn compare(a: &[u8], b: &[u8]) -> Ordering {
    let (ka, kb) = (&a[..a.len() - 8], &b[..b.len() - 8]);
    ka.cmp(kb)
        .then_with(|| (u64_at(b, kb.len()) >> 8).cmp(&(u64_at(a, ka.len()) >> 8)))
}

fn unmask(crc: u32) -> u32 {
    crc.wrapping_sub(0xa282_ead8).rotate_left(15)
}

/// Reads until `buf` is full or the file ends; returns the bytes read.
fn fill(r: &mut impl Read, buf: &mut [u8]) -> Checked<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(got) => n += got,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(n)
}

/// Every whole record of a log or manifest, up to a torn tail.
fn records(f: File, name: &str, mut each: impl FnMut(&[u8]) -> Checked<()>) -> Checked<()> {
    let mut r = BufReader::new(f);
    let mut record = Vec::new();
    let mut in_block = 0;
    loop {
        let left = LOG_BLOCK - in_block;
        if left < LOG_HEADER {
            let mut padding = [0u8; LOG_HEADER];
            if fill(&mut r, &mut padding[..left])? < left {
                return Ok(());
            }
            in_block = 0;
        }
        let mut head = [0u8; LOG_HEADER];
        if fill(&mut r, &mut head)? < LOG_HEADER {
            return Ok(());
        }
        in_block += LOG_HEADER;
        let len = usize::from(u16::from_le_bytes([head[4], head[5]]));
        let kind = head[6];
        let start = record.len();
        record.resize(start + len, 0);
        let got = fill(&mut r, &mut record[start..])?;
        let crc = crc32c::crc32c_append(crc32c::crc32c(&[kind]), &record[start..start + got]);
        if crc != unmask(u32_at(&head, 0)) {
            return Ok(());
        }
        in_block += len;
        if got < len || in_block > LOG_BLOCK || !(1..=4).contains(&kind) {
            return bad(format_args!("a record of {name}"));
        }
        // Whole (1) or last piece (4) of a record.
        if kind == 1 || kind == 4 {
            if record.is_empty() {
                return Ok(());
            }
            each(&record)?;
            record.clear();
        }
    }
}

/// One write batch of a log.
fn batch(b: &[u8]) -> Option<()> {
    let seq = u64_at(b, 0);
    let count = u64::from(u32_at(b, 8));
    if seq > MAX_NUMBER || seq + count == 0 {
        return None;
    }
    let mut c = Cursor(&b[BATCH_HEADER..]);
    let mut n = 0;
    while !c.0.is_empty() {
        match c.take(1)?[0] {
            0 => drop(c.string()?),
            1 => {
                c.string()?;
                c.string()?;
            }
            _ => return None,
        }
        n += 1;
    }
    (n == count).then_some(())
}

struct TableFile {
    number: u64,
    smallest: Vec<u8>,
    largest: Vec<u8>,
}

/// What the manifest says is live.
#[derive(Default)]
struct Manifest {
    log: u64,
    prev_log: u64,
    next_file: Option<u64>,
    added: [Vec<TableFile>; LEVELS],
    deleted: [HashSet<u64>; LEVELS],
}

impl Manifest {
    /// Applies one version edit.
    fn apply(&mut self, edit: &[u8]) -> Option<()> {
        let mut c = Cursor(edit);
        let mut added = Vec::new();
        while !c.0.is_empty() {
            match c.varint()? {
                1 => {
                    if c.string()? != b"leveldb.BytewiseComparator" {
                        return None;
                    }
                }
                2 => self.log = c.number()?,
                3 => self.next_file = Some(c.number()?),
                4 => drop(c.number()?),
                5 => {
                    c.level()?;
                    c.internal_key()?;
                }
                6 => {
                    let level = c.level()?;
                    self.deleted[level].insert(c.number()?);
                }
                7 => {
                    let level = c.level()?;
                    let number = c.number().filter(|n| *n > 0)?;
                    c.number()?;
                    let smallest = c.internal_key()?.to_vec();
                    let largest = c.internal_key()?.to_vec();
                    added.push((
                        level,
                        TableFile {
                            number,
                            smallest,
                            largest,
                        },
                    ));
                }
                9 => self.prev_log = c.number()?,
                _ => return None,
            }
        }
        // An edit's deletions come before its additions, wherever they stand.
        for (level, file) in added {
            self.deleted[level].remove(&file.number);
            self.added[level].push(file);
        }
        Some(())
    }

    /// The live tables, after checking that no two of a sorted level overlap.
    fn live(mut self) -> Checked<HashSet<u64>> {
        let mut live = HashSet::new();
        for (level, (files, gone)) in self.added.iter_mut().zip(&self.deleted).enumerate() {
            files.retain(|f| !gone.contains(&f.number));
            files.sort_by(|a, b| compare(&a.smallest, &b.smallest));
            if level > 0
                && files
                    .windows(2)
                    .any(|w| compare(&w[0].largest, &w[1].smallest) != Ordering::Less)
            {
                return bad(format_args!("tables of level {level} overlap"));
            }
            live.extend(files.iter().map(|f| f.number));
        }
        Ok(live)
    }
}

/// The entries of a decoded block, in order. The offsets a search may jump to
/// must each be the start of an entry that stands alone.
fn entries(block: &[u8], mut each: impl FnMut(&[u8], &[u8]) -> Option<()>) -> Option<()> {
    let restarts = u32_at(block, block.len().checked_sub(4)?) as usize;
    let end = block
        .len()
        .checked_sub(4)?
        .checked_sub(restarts.checked_mul(4)?)?;
    let mut jumps = (0..restarts).map(|i| u32_at(block, end + 4 * i) as usize);
    // The first is the start of the block, even of an empty one.
    if jumps.next()? != 0 {
        return None;
    }
    let mut jump = jumps.next();
    let mut key: Vec<u8> = Vec::new();
    let mut c = Cursor(&block[..end]);
    while !c.0.is_empty() {
        let at = end - c.0.len();
        let shared = usize::try_from(c.varint()?).ok()?;
        let own = c.varint()?;
        let value = c.varint()?;
        if shared > key.len() {
            return None;
        }
        if jump == Some(at) {
            if shared != 0 {
                return None;
            }
            jump = jumps.next();
        }
        key.truncate(shared);
        key.extend_from_slice(c.take(own)?);
        if key.len() < 8 {
            return None;
        }
        each(&key, c.take(value)?)?;
    }
    // One that is left points into the middle of an entry, or backwards.
    jump.is_none().then_some(())
}

struct Table<'a> {
    file: File,
    len: u64,
    /// What is left of [`MAX_EXPANDED_BYTES`].
    budget: &'a mut u64,
}

impl Table<'_> {
    fn bytes(&mut self, offset: u64, size: u64) -> Option<Vec<u8>> {
        if offset.checked_add(size)? > self.len {
            return None;
        }
        let mut b = vec![0; usize::try_from(size).ok()?];
        self.file.seek(SeekFrom::Start(offset)).ok()?;
        self.file.read_exact(&mut b).ok()?;
        Some(b)
    }

    fn spend(&mut self, n: usize) -> Option<()> {
        *self.budget = self.budget.checked_sub(n as u64)?;
        Some(())
    }

    /// The block a handle names, checked and decompressed.
    fn block(&mut self, (offset, size): (u64, u64)) -> Option<Vec<u8>> {
        let mut raw = self.bytes(offset, size.checked_add(BLOCK_TRAILER as u64)?)?;
        let body = raw.len() - BLOCK_TRAILER;
        if crc32c::crc32c(&raw[..=body]) != unmask(u32_at(&raw, body + 1)) {
            return None;
        }
        let kind = raw[body];
        raw.truncate(body);
        let block = match kind {
            0 => raw,
            1 if snap::raw::decompress_len(&raw).ok()? <= MAX_BLOCK_BYTES => {
                snap::raw::Decoder::new().decompress_vec(&raw).ok()?
            }
            _ => return None,
        };
        self.spend(block.len())?;
        (block.len() > 4).then_some(block)
    }

    fn check(&mut self) -> Option<()> {
        let footer = self.bytes(self.len.checked_sub(FOOTER as u64)?, FOOTER as u64)?;
        if footer[FOOTER - 8..] != TABLE_MAGIC {
            return None;
        }
        let mut c = Cursor(&footer[..FOOTER - 8]);
        let meta = (c.varint()?, c.varint()?);
        let index = (c.varint()?, c.varint()?);

        let mut filter = None;
        let meta = self.block(meta)?;
        entries(&meta, |k, v| {
            if k == FILTER_NAME {
                let mut c = Cursor(v);
                filter = Some((c.varint()?, c.varint()?));
            }
            Some(())
        })?;
        let filter = match filter.filter(|(_, size)| *size > 0) {
            Some((offset, size)) => Some(self.bytes(offset, size)?),
            None => None,
        };

        // Data blocks follow one another, so no byte is read twice.
        let mut blocks = Vec::new();
        let mut free = 0;
        let index = self.block(index)?;
        entries(&index, |_, v| {
            let mut c = Cursor(v);
            let (offset, size) = (c.varint()?, c.varint()?);
            if offset < free {
                return None;
            }
            free = offset.checked_add(size)?;
            blocks.push((offset, size));
            Some(())
        })?;
        let mut last: Vec<u8> = Vec::new();
        for handle in blocks {
            if let Some(f) = &filter {
                filter_range(f, handle.0)?;
            }
            let block = self.block(handle)?;
            entries(&block, |k, _| {
                // What the key takes once written out, before comparing it.
                self.spend(k.len())?;
                if !last.is_empty() && compare(&last, k) != Ordering::Less {
                    return None;
                }
                last.clear();
                last.extend_from_slice(k);
                Some(())
            })?;
        }
        Some(())
    }
}

/// The bloom filter of the data block at `offset`: in the filter block, and
/// at least one byte of bits and the probe count.
fn filter_range(filter: &[u8], offset: u64) -> Option<()> {
    let tail = filter.len().checked_sub(5)?;
    let offsets = u32_at(filter, tail) as usize;
    let count = tail.checked_sub(offsets)? / 4;
    let i = usize::try_from(offset >> FILTER_BASE_LG).ok()?;
    if filter[tail + 4] != FILTER_BASE_LG || i >= count {
        return None;
    }
    // The last filter ends where the offsets begin, which is what follows them.
    let begin = u32_at(filter, offsets + 4 * i) as usize;
    let end = u32_at(filter, offsets + 4 * (i + 1)) as usize;
    (begin + 2 <= end && end <= offsets).then_some(())
}

fn open(dir: &Path, name: &str) -> Checked<File> {
    open_regular(&dir.join(name)).map_err(|e| format!("damaged files: {name}: {e}"))
}

fn manifest(dir: &Path) -> Checked<Manifest> {
    let mut m = Manifest::default();
    let f = match open_regular(&dir.join("CURRENT")) {
        // A new store.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(m),
        Err(e) => return bad(format_args!("CURRENT: {e}")),
        Ok(f) => f,
    };
    let mut current = String::new();
    let _ = f.take(64).read_to_string(&mut current);
    let Some(name) = current.strip_suffix('\n').filter(|n| {
        n.strip_prefix("MANIFEST-")
            .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
    }) else {
        return bad("CURRENT does not name a manifest");
    };
    records(open(dir, name)?, name, |edit| match m.apply(edit) {
        Some(()) => Ok(()),
        None => bad(format_args!("an edit of {name}")),
    })?;
    if m.next_file.is_none_or(|next| m.log > next) {
        return bad(format_args!("{name} does not say which files are next"));
    }
    Ok(m)
}

/// Checks everything the library reads when it opens the store in `dir` and
/// walks it. A folder without a database passes.
pub(crate) fn store(dir: &Path) -> Checked<()> {
    let m = manifest(dir)?;
    let mut logs = Vec::new();
    for e in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
        let name = e.map_err(|e| e.to_string())?.file_name();
        let Some(name) = name.to_str() else { continue };
        let (number, kind) = match name.strip_prefix("MANIFEST-") {
            Some(n) => (n, ""),
            None => name.split_once('.').unwrap_or((name, "")),
        };
        let Ok(number) = number.parse::<u64>() else {
            continue;
        };
        if number > MAX_NUMBER {
            return bad("a file number is out of range");
        }
        if kind == "log" && (number >= m.log || number == m.prev_log) {
            logs.push(number);
        }
    }
    for number in logs {
        let name = format!("{number:06}.log");
        records(open(dir, &name)?, &name, |b| {
            // Shorter than a header: LevelDB skips it.
            if b.len() < BATCH_HEADER || batch(b).is_some() {
                Ok(())
            } else {
                bad(format_args!("a batch of {name}"))
            }
        })?;
    }
    let mut budget = MAX_EXPANDED_BYTES;
    for number in m.live()? {
        let name = format!("{number:06}.ldb");
        let file = open(dir, &name)?;
        let len = file.metadata().map_err(|e| e.to_string())?.len();
        let mut table = Table {
            file,
            len,
            budget: &mut budget,
        };
        if table.check().is_none() {
            return bad(format_args!("table {name}"));
        }
    }
    Ok(())
}
