// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Append-only history files with a hard size limit.
//!
//! A journal is at most two files: the active one (`<name>`) and the one
//! rotated out before it (`<name>.1`). Lines are only ever appended to the
//! active file. When the next line would take it past the segment size, it
//! is renamed over the rotated one (O(1), which drops the oldest lines) and
//! a new active file starts. So a journal never holds more than two
//! segments, and no write costs more than the lines it adds.
//!
//! A store that must take lines *out* (an erased account, expired entries)
//! or repair a gap after a failed write replaces the journal with a
//! snapshot of the bounded part it keeps in memory ([`replace`]).
//!
//! - **Crash safety.** A snapshot supersedes the rotated file too. While
//!   that file exists the snapshot starts with [`STANDS_ALONE`], so a stop
//!   between writing the snapshot and deleting the rotated file is finished
//!   by the next [`load`] instead of bringing the old lines back.
//! - **Oversized files.** Earlier relays let the file grow without a limit.
//!   [`load`] never reads or copies such a file whole: it renames it aside
//!   (`<name>.oversized-<unix seconds>`), reads a bounded window at its end
//!   and asks for a snapshot of that. A stop before the snapshot is written
//!   leaves neither journal file, which the next [`load`] takes as "read
//!   the window again". The file set aside is the operator's to archive;
//!   the relay never deletes it.

use std::io::{self, BufRead, BufReader, Read as _, Seek as _, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::assertion::{now_secs, remove_if_present, write_private_with};

/// Longest line read back. A longer one (no store writes one) is skipped
/// without being held in memory.
pub const MAX_LINE_BYTES: usize = 64 << 10;

/// First line of a snapshot that replaces the rotated file as well.
const STANDS_ALONE: &[u8] = b"{\"journal\":\"snapshot\"}\n";

const ROTATED_SUFFIX: &str = ".1";
const OVERSIZED_SUFFIX: &str = ".oversized-";

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// The file rotated out before the active one at `path`.
pub fn rotated_path(path: &Path) -> PathBuf {
    with_suffix(path, ROTATED_SUFFIX)
}

fn file_len(path: &Path) -> io::Result<Option<u64>> {
    match std::fs::metadata(path) {
        Ok(m) => Ok(Some(m.len())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Tests: the order of the steps that must survive a power cut.
#[cfg(test)]
thread_local! {
    static STEPS: std::cell::RefCell<Vec<&'static str>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn note(step: &'static str) {
    STEPS.with(|s| s.borrow_mut().push(step));
}

#[cfg(not(test))]
fn note(_step: &'static str) {}

/// Makes a rename or a removal in `path`'s directory durable.
fn sync_dir(path: &Path) -> io::Result<()> {
    note("sync");
    #[cfg(unix)]
    std::fs::File::open(crate::handover::dir_of(path))?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Renames `from` to `to`, durably.
fn rename(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::rename(from, to)?;
    note("rename");
    sync_dir(from)
}

/// Removes the file rotated out before the active one at `path`, durably:
/// what comes next relies on it being gone, after a power cut too. (So it
/// syncs even when the file is gone already: whoever removed it may have
/// stopped before doing so.)
fn remove_rotated(path: &Path) -> io::Result<()> {
    remove_if_present(&rotated_path(path))?;
    note("remove");
    sync_dir(path)
}

/// Appends `lines` to `path` and `fdatasync`s them; on a failure the file is
/// cut back to where it was, so no torn line stays.
pub(crate) fn append(path: &Path, lines: &[u8]) -> io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    let before = file.metadata()?.len();
    let written = file.write_all(lines).and_then(|()| file.sync_data());
    if written.is_err() {
        let _ = file.set_len(before);
    }
    written
}

/// How many bytes of `lines` (complete lines) fit in `room`, cut at a line
/// end.
fn whole_lines(lines: &[u8], room: u64) -> usize {
    let room = usize::try_from(room).unwrap_or(usize::MAX);
    if lines.len() <= room {
        return lines.len();
    }
    lines[..room]
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(0, |i| i + 1)
}

/// Appends `lines` to the journal at `path`, rotating whenever the next line
/// would take the active file past `segment` bytes.
pub(crate) fn append_rotating(path: &Path, mut lines: &[u8], segment: u64) -> io::Result<()> {
    while !lines.is_empty() {
        let len = file_len(path)?.unwrap_or(0);
        let mut n = whole_lines(lines, segment.saturating_sub(len));
        if n == 0 {
            if len > 0 {
                rename(path, &rotated_path(path))?;
                continue;
            }
            // A single line longer than a segment gets its own.
            n = lines
                .iter()
                .position(|b| *b == b'\n')
                .map_or(lines.len(), |i| i + 1);
        }
        append(path, &lines[..n])?;
        lines = &lines[n..];
    }
    Ok(())
}

/// Replaces the whole journal (both files) with what `encode` writes.
pub(crate) fn replace(
    path: &Path,
    encode: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> io::Result<()> {
    let supersedes = file_len(&rotated_path(path))?.is_some();
    write_private_with(path, |out| {
        if supersedes {
            out.write_all(STANDS_ALONE)?;
        }
        encode(out)
    })?;
    if supersedes {
        remove_rotated(path)?;
    }
    Ok(())
}

/// Calls `each` with every line of `reader` (without its newline) and its
/// offset from where `reader` started; with `None` for one that is torn (no
/// newline at the end of the file) or longer than `max`. Holds at most one
/// line of `max` bytes.
fn for_each_line(
    reader: &mut impl BufRead,
    max: usize,
    mut each: impl FnMut(u64, Option<&[u8]>) -> io::Result<()>,
) -> io::Result<()> {
    let mut line = Vec::new();
    let mut too_long = false;
    let (mut start, mut at) = (0u64, 0u64);
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            if at > start {
                each(start, None)?;
            }
            return Ok(());
        }
        let newline = buf.iter().position(|b| *b == b'\n');
        let part = &buf[..newline.unwrap_or(buf.len())];
        if too_long || line.len() + part.len() > max {
            too_long = true;
            line.clear();
        } else {
            line.extend_from_slice(part);
        }
        let used = part.len() + usize::from(newline.is_some());
        reader.consume(used);
        at += used as u64;
        if newline.is_some() {
            each(start, (!too_long).then_some(line.as_slice()))?;
            line.clear();
            too_long = false;
            start = at;
        }
    }
}

fn is_blank(line: &[u8]) -> bool {
    line.iter().all(u8::is_ascii_whitespace)
}

/// What [`load`] (or [`read_tail`]) read.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Loaded {
    /// Bytes read from disk.
    pub bytes: u64,
    /// Lines that were torn, too long or that the store refused.
    pub unreadable: usize,
    /// The store must write a snapshot of what it kept before it appends:
    /// the files hold unreadable lines, or none at all yet.
    pub rewrite: bool,
}

/// Reads the last `window` bytes of `path` (nothing when it is missing),
/// line by line from the first line that starts in them. `each` returns
/// whether it could use the line.
pub(crate) fn read_tail(
    path: &Path,
    window: u64,
    each: &mut dyn FnMut(&[u8]) -> bool,
) -> io::Result<Loaded> {
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Loaded::default()),
        Err(e) => return Err(e),
    };
    let len = file.metadata()?.len();
    // One byte early: the line that starts exactly at the window is whole.
    let from = match len.saturating_sub(window) {
        0 => 0,
        n => n - 1,
    };
    file.seek(SeekFrom::Start(from))?;
    let bytes = len - from;
    let mut loaded = Loaded {
        bytes,
        ..Loaded::default()
    };
    // Bounded even if the file were to grow meanwhile.
    let mut reader = BufReader::new(file.take(bytes));
    for_each_line(&mut reader, MAX_LINE_BYTES, |at, line| {
        if from > 0 && at == 0 {
            return Ok(()); // The end of a line that starts before the window.
        }
        let used = line.is_some_and(|l| is_blank(l) || each(l));
        if !used {
            loaded.unreadable += 1;
        }
        Ok(())
    })?;
    loaded.rewrite = loaded.unreadable > 0;
    Ok(loaded)
}

/// Whether the active file is a snapshot that replaces the rotated one.
fn stands_alone(path: &Path) -> io::Result<bool> {
    let mut head = Vec::with_capacity(STANDS_ALONE.len());
    match std::fs::File::open(path) {
        Ok(f) => f.take(STANDS_ALONE.len() as u64).read_to_end(&mut head)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    Ok(head == STANDS_ALONE)
}

/// Renames the journal's active file aside if it is larger than `segment`
/// (an earlier relay wrote it). Returns where it went.
///
/// A failed rename is an error, never ignored: going on with the file in
/// place would later rotate or replace it, which deletes it.
pub(crate) fn set_aside_oversized(path: &Path, segment: u64) -> io::Result<Option<PathBuf>> {
    let Some(bytes) = file_len(path)?.filter(|n| *n > segment) else {
        return Ok(None);
    };
    // Older than the whole window about to be read. Removed first: once the
    // active file is gone, a rotated one would read as an ordinary stop in
    // the middle of a rotation.
    remove_rotated(path)?;
    let mut stamp = now_secs();
    let aside = loop {
        let to = with_suffix(path, &format!("{OVERSIZED_SUFFIX}{stamp}"));
        if file_len(&to)?.is_none() {
            break to;
        }
        stamp += 1;
    };
    rename(path, &aside)?;
    tracing::warn!(
        alert = "state_journal_set_aside",
        from = %path.display(),
        to = %aside.display(),
        bytes,
        limit = segment,
        "state journal larger than its limit: moved aside whole, only its newest entries stay in use; archive the moved file, then remove it from the state volume"
    );
    Ok(Some(aside))
}

/// The files [`set_aside_oversized`] made for `path` that are still there,
/// oldest first.
pub(crate) fn set_aside_files(path: &Path) -> io::Result<Vec<PathBuf>> {
    let Some(name) = path.file_name() else {
        return Ok(Vec::new());
    };
    let prefix = format!("{}{OVERSIZED_SUFFIX}", name.to_string_lossy());
    let entries = match std::fs::read_dir(crate::handover::dir_of(path)) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        let stamp = entry
            .file_name()
            .to_string_lossy()
            .strip_prefix(&prefix)
            .and_then(|s| s.parse::<u64>().ok());
        if let Some(stamp) = stamp {
            found.push((stamp, entry.path()));
        }
    }
    found.sort();
    Ok(found.into_iter().map(|(_, p)| p).collect())
}

/// Reads the journal at `path`, oldest line first, without ever reading more
/// than two segments of `segment` bytes. Of an oversized file, which is set
/// aside, only the last `window` bytes are read.
pub(crate) fn load(
    path: &Path,
    segment: u64,
    window: u64,
    each: &mut dyn FnMut(&[u8]) -> bool,
) -> io::Result<Loaded> {
    let marker = STANDS_ALONE.strip_suffix(b"\n").unwrap_or(STANDS_ALONE);
    let each: &mut dyn FnMut(&[u8]) -> bool = &mut |line: &[u8]| line == marker || each(line);
    let rotated = rotated_path(path);
    let mut aside = set_aside_oversized(path, segment)?;
    if aside.is_none() && file_len(path)?.is_none() && file_len(&rotated)?.is_none() {
        // Stopped after setting a file aside, before the snapshot of its
        // window was written (every later state has one of the two files).
        aside = set_aside_files(path)?.pop();
    }
    if let Some(aside) = aside {
        let mut loaded = read_tail(&aside, window, each)?;
        loaded.rewrite = true;
        return Ok(loaded);
    }
    let alone = stands_alone(path)?;
    let mut loaded = Loaded::default();
    if alone {
        // Finishes a replacement that stopped before this removal.
        remove_rotated(path)?;
    } else {
        loaded = read_tail(&rotated, segment, each)?;
    }
    let active = read_tail(path, segment, each)?;
    loaded.bytes += active.bytes;
    loaded.unreadable += active.unreadable;
    loaded.rewrite |= active.rewrite;
    Ok(loaded)
}

/// Writes spaces over `len` bytes at `at`.
fn blank(out: &mut std::fs::File, at: u64, len: u64) -> io::Result<()> {
    out.seek(SeekFrom::Start(at))?;
    io::copy(&mut io::repeat(b' ').take(len), out)?;
    Ok(())
}

/// Overwrites lines of `path` in place, reading it as a stream: for each
/// line `edit` returns the bytes to put there instead, or `None` to leave
/// it. A replacement is padded with spaces to the line's length; one that
/// is longer is an error. The file is never copied and keeps its size.
/// Returns how many lines changed.
///
/// A line longer than [`MAX_LINE_BYTES`] is not held: `matches` sees it in
/// pieces that overlap by `overlap` bytes (the longest text it looks for),
/// and if it is found in one the whole line is blanked.
///
/// An edit cut short by a crash can leave a line that starts with spaces and
/// goes on with a rest of the old one. Nothing else writes such a line, so
/// it is blanked.
///
/// Gives up with an error soon after `stop` is true.
pub(crate) fn edit_in_place(
    path: &Path,
    overlap: usize,
    mut edit: impl FnMut(&[u8]) -> io::Result<Option<Vec<u8>>>,
    matches: impl Fn(&[u8]) -> bool,
    stop: impl Fn() -> bool,
) -> io::Result<usize> {
    let mut reader = BufReader::with_capacity(256 << 10, std::fs::File::open(path)?);
    let mut out = std::fs::OpenOptions::new().write(true).open(path)?;
    let mut changed = 0;
    let mut line = Vec::new();
    // Once the line is too long: whether it must go.
    let mut long: Option<bool> = None;
    let (mut start, mut at) = (0u64, 0u64);
    loop {
        // At least once per buffer, also within a line.
        if stop() {
            return Err(io::Error::other("stopped"));
        }
        let buf = reader.fill_buf()?;
        let end_of_file = buf.is_empty();
        let newline = buf.iter().position(|b| *b == b'\n');
        let part = newline.unwrap_or(buf.len());
        line.extend_from_slice(&buf[..part]);
        reader.consume(part + usize::from(newline.is_some()));
        at += part as u64;
        if long.is_some() || line.len() > MAX_LINE_BYTES {
            let go = long.unwrap_or(line.first() == Some(&b' ')) || matches(&line);
            long = Some(go);
            let seen = line.len().saturating_sub(overlap);
            line.drain(..seen);
        }
        if newline.is_none() && !end_of_file {
            continue;
        }
        match long {
            Some(true) => {
                blank(&mut out, start, at - start)?;
                changed += 1;
            }
            Some(false) => {}
            None if is_blank(&line) => {}
            None => {
                let new = if line[0] == b' ' {
                    Some(Vec::new())
                } else {
                    edit(&line)?
                };
                if let Some(mut new) = new {
                    if new.len() > line.len() {
                        return Err(io::Error::other("replacement longer than its line"));
                    }
                    new.resize(line.len(), b' ');
                    out.seek(SeekFrom::Start(start))?;
                    out.write_all(&new)?;
                    changed += 1;
                }
            }
        }
        if end_of_file {
            break;
        }
        line.clear();
        long = None;
        at += 1;
        start = at;
    }
    // Even with nothing changed: an earlier run may have stopped after its
    // edits and before this.
    out.sync_all()?;
    Ok(changed)
}

/// The last [`stamp`] given out, or read back ([`stamped`]).
static LAST_STAMP: std::sync::Mutex<u64> = std::sync::Mutex::new(0);

/// When something is recorded, in microseconds since the Unix epoch, and
/// always later than every stamp before it. So stamps order entries of
/// different logs as they were recorded, however many share a second.
pub(crate) fn stamp() -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX));
    let mut last = LAST_STAMP.lock().unwrap_or_else(|p| p.into_inner());
    *last = now.max(last.saturating_add(1));
    *last
}

/// Notes a stamp read from disk, so that new ones are later even if the
/// clock went back since.
pub(crate) fn stamped(at: u64) {
    let mut last = LAST_STAMP.lock().unwrap_or_else(|p| p.into_inner());
    *last = at.max(*last);
}

/// The [`stamp`] to order an entry by: its own, or for one an earlier relay
/// wrote without (0) the start of the second `ts` it has.
pub(crate) fn stamp_or(at: u64, ts: u64) -> u64 {
    match at {
        0 => ts.saturating_mul(1_000_000),
        at => at,
    }
}

/// How many of the oldest entries each log must drop so that all of them
/// together hold at most `max_entries` entries and `max_bytes` bytes. `logs`
/// yields each log's entries oldest first as `(stamp, bytes)`; stamps are
/// compared across logs, and a log only ever loses a prefix. Of entries with
/// the same stamp (only earlier relays', which know the second) those with
/// the most after them in their log go first, so no log is favoured.
pub(crate) fn excess<L>(
    logs: impl Iterator<Item = L>,
    max_entries: usize,
    max_bytes: u64,
) -> Vec<usize>
where
    L: Iterator<Item = (u64, u64)>,
{
    let mut all = Vec::new();
    let mut lens = Vec::new();
    let mut bytes = 0u64;
    for (i, log) in logs.enumerate() {
        // Never older than what came before it in its log, whatever the
        // clock did, so the sort below keeps each log's order.
        let mut age = 0;
        let mut len = 0usize;
        for (at, size) in log {
            age = at.max(age);
            bytes += size;
            all.push((age, i, len, size));
            len += 1;
        }
        lens.push(len);
    }
    let mut drop = vec![0; lens.len()];
    let mut left = all.len();
    if left <= max_entries && bytes <= max_bytes {
        return drop;
    }
    all.sort_by_key(|(age, i, at, _)| (*age, std::cmp::Reverse(lens[*i] - *at), *i));
    for (_, i, _, size) in all {
        if left <= max_entries && bytes <= max_bytes {
            break;
        }
        drop[i] += 1;
        left -= 1;
        bytes -= size;
    }
    drop
}

/// The length of `s` inside a JSON string, as serde_json writes it.
pub(crate) fn json_len(s: &str) -> usize {
    s.bytes()
        .map(|b| match b {
            b'"' | b'\\' | 0x08 | 0x09 | 0x0a | 0x0c | 0x0d => 2,
            0..=0x1f => 6,
            _ => 1,
        })
        .sum()
}

/// Cuts `text` to at most `max` bytes, at a character boundary.
pub(crate) fn clip(text: &mut String, max: usize) {
    if text.len() > max {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
}

/// Notes `key` as done at `now` in `seen`, unless it was within the last
/// `interval` seconds. Returns whether it was noted. `seen` holds at most
/// `max` keys: past that the expired ones go, then the oldest quarter.
pub(crate) fn throttle(
    seen: &mut std::collections::HashMap<String, u64>,
    key: &str,
    now: u64,
    interval: u64,
    max: usize,
) -> bool {
    if seen
        .get(key)
        .is_some_and(|last| now.saturating_sub(*last) < interval)
    {
        return false;
    }
    if seen.len() >= max {
        seen.retain(|_, last| now.saturating_sub(*last) < interval);
        if seen.len() > max - max / 4 {
            let mut ages: Vec<(u64, String)> = seen.iter().map(|(k, t)| (*t, k.clone())).collect();
            ages.sort();
            for (_, k) in ages.into_iter().take(max / 4 + 1) {
                seen.remove(&k);
            }
        }
    }
    seen.insert(key.to_owned(), now);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(n: usize) -> Vec<u8> {
        format!("{{\"n\":\"{n:06}\"}}\n").into_bytes()
    }

    /// The `n` of every line the journal yields.
    fn numbers(path: &Path, segment: u64, window: u64) -> (Vec<usize>, Loaded) {
        let mut got = Vec::new();
        let loaded = load(
            path,
            segment,
            window,
            &mut |l: &[u8]| match serde_json::from_slice::<serde_json::Value>(l) {
                Ok(v) => {
                    got.push(v["n"].as_str().unwrap().parse().unwrap());
                    true
                }
                Err(_) => false,
            },
        )
        .unwrap();
        (got, loaded)
    }

    fn total(dir: &Path) -> u64 {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().metadata().unwrap().len())
            .sum()
    }

    #[test]
    fn appends_rotate_and_never_exceed_two_segments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j.jsonl");
        let segment = 200;
        for n in 0..500 {
            append_rotating(&path, &line(n), segment).unwrap();
            assert!(total(dir.path()) <= 2 * segment, "at line {n}");
        }
        let (got, loaded) = numbers(&path, segment, segment);
        assert_eq!(*got.last().unwrap(), 499);
        assert!(got.windows(2).all(|w| w[1] == w[0] + 1), "no gap: {got:?}");
        assert!(
            got.len() as u64 * 15 > segment - 15,
            "a whole segment stays"
        );
        assert!(!loaded.rewrite);
        // One batch larger than both segments keeps its newest lines.
        let batch: Vec<u8> = (500..600).flat_map(line).collect();
        append_rotating(&path, &batch, segment).unwrap();
        assert!(total(dir.path()) <= 2 * segment);
        assert_eq!(*numbers(&path, segment, segment).0.last().unwrap(), 599);
    }

    #[test]
    fn a_stop_between_the_rename_and_the_next_append_loses_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j.jsonl");
        append_rotating(&path, &[line(1), line(2)].concat(), 1000).unwrap();
        std::fs::rename(&path, rotated_path(&path)).unwrap();
        assert_eq!(numbers(&path, 1000, 1000).0, [1, 2]);
        append_rotating(&path, &line(3), 1000).unwrap();
        assert_eq!(numbers(&path, 1000, 1000).0, [1, 2, 3]);
    }

    #[test]
    fn a_snapshot_supersedes_the_rotated_file_even_when_cut_short() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j.jsonl");
        append_rotating(&path, &line(1), 1000).unwrap();
        std::fs::rename(&path, rotated_path(&path)).unwrap();
        append_rotating(&path, &line(2), 1000).unwrap();
        let old = std::fs::read(rotated_path(&path)).unwrap();
        replace(&path, |out| out.write_all(&line(3))).unwrap();
        assert!(!rotated_path(&path).exists());
        // As if the process had died before removing the rotated file.
        std::fs::write(rotated_path(&path), old).unwrap();
        assert_eq!(numbers(&path, 1000, 1000).0, [3]);
        assert!(!rotated_path(&path).exists(), "the load finished the job");
        // With nothing to supersede the file is just its lines.
        replace(&path, |out| out.write_all(&line(4))).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), line(4));
    }

    #[test]
    fn an_oversized_file_is_set_aside_whole_and_only_its_tail_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j.jsonl");
        let old: Vec<u8> = (0..1000).flat_map(line).collect();
        std::fs::write(&path, &old).unwrap();
        // The window starts exactly at a line: that line counts.
        let (got, loaded) = numbers(&path, 200, 150);
        assert_eq!(got, (990..1000).collect::<Vec<_>>());
        assert!(loaded.bytes <= 151, "{loaded:?}");
        assert!(loaded.rewrite);
        let aside = set_aside_files(&path).unwrap();
        assert_eq!(aside.len(), 1);
        assert!(!path.exists());
        assert_eq!(std::fs::read(&aside[0]).unwrap(), old, "byte for byte");

        // Stopped before the snapshot: the next start reads the window again.
        assert_eq!(numbers(&path, 200, 150).0, got);
        assert_eq!(set_aside_files(&path).unwrap(), aside);
        // With the snapshot written, the file aside is never read again.
        replace(&path, |out| out.write_all(&line(7))).unwrap();
        assert_eq!(numbers(&path, 200, 150).0, [7]);
        // Another oversized file never lands on the first one.
        std::fs::write(&path, &old).unwrap();
        numbers(&path, 200, 150);
        assert_eq!(set_aside_files(&path).unwrap().len(), 2);
        assert_eq!(std::fs::read(&aside[0]).unwrap(), old);
    }

    #[test]
    fn torn_and_overlong_lines_are_counted_not_held() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j.jsonl");
        let mut raw = line(1);
        raw.extend(std::iter::repeat_n(b'x', 3 * MAX_LINE_BYTES));
        raw.push(b'\n');
        raw.extend(line(2));
        raw.extend(b"{\"n\":");
        std::fs::write(&path, raw).unwrap();
        let (got, loaded) = numbers(&path, 1 << 20, 1 << 20);
        assert_eq!(got, [1, 2]);
        assert_eq!(loaded.unreadable, 2);
        assert!(loaded.rewrite);
    }

    #[test]
    fn lines_are_edited_in_place_without_moving_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old");
        std::fs::write(&path, "keep\nblank me\nshorten\nlast\n").unwrap();
        let edit = |l: &[u8]| {
            Ok(match l {
                b"blank me" => Some(Vec::new()),
                b"shorten" => Some(b"s".to_vec()),
                _ => None,
            })
        };
        let n = edit_in_place(&path, 8, edit, |_| false, || false).unwrap();
        assert_eq!(n, 2);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "keep\n        \ns      \nlast\n"
        );
        let long = |_: &[u8]| Ok(Some(vec![b'x'; 99]));
        assert!(edit_in_place(&path, 8, long, |_| false, || false).is_err());
    }

    #[test]
    fn a_line_of_any_length_is_searched_and_blanked_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old");
        let has = |needle: &'static [u8]| {
            move |piece: &[u8]| piece.windows(needle.len()).any(|w| w == needle)
        };
        // The name at every place a piece can end: the reader's buffer is
        // 256 KiB.
        for name_at in [0, MAX_LINE_BYTES, (256 << 10) - 3, (512 << 10) - 5, 700_000] {
            let mut long = vec![b'x'; 700_000];
            long.splice(name_at..name_at, *b"ada-sub");
            let mut other = vec![b'y'; 400_000];
            other.push(b'\n');
            let raw = [&other[..], &long, b"\nshort\n", &other].concat();
            std::fs::write(&path, &raw).unwrap();
            let n = edit_in_place(&path, 7, |_| Ok(None), has(b"ada-sub"), || false).unwrap();
            assert_eq!(n, 1, "name at {name_at}");
            let blank = vec![b' '; long.len()];
            let want = [&other[..], &blank, b"\nshort\n", &other].concat();
            assert!(std::fs::read(&path).unwrap() == want, "name at {name_at}");
        }
        // Torn at the end of the file, too.
        let torn = [vec![b'x'; 300_000], b"ada-sub".to_vec()].concat();
        std::fs::write(&path, &torn).unwrap();
        edit_in_place(&path, 7, |_| Ok(None), has(b"ada-sub"), || false).unwrap();
        assert!(std::fs::read(&path).unwrap().iter().all(|b| *b == b' '));
    }

    #[test]
    fn the_rest_of_an_edit_cut_short_is_blanked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old");
        std::fs::write(&path, "    \"device\":\"dev_1\"}\n{}\n").unwrap();
        edit_in_place(&path, 8, |_| Ok(None), |_| false, || false).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.trim_start(), "{}\n");
        assert_eq!(text.len(), 25);
    }

    #[test]
    fn the_rotated_file_is_durably_gone_before_the_active_one_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j.jsonl");
        std::fs::write(rotated_path(&path), line(1)).unwrap();
        std::fs::write(&path, [line(2), line(3)].concat()).unwrap();
        STEPS.with(|s| s.borrow_mut().clear());
        set_aside_oversized(&path, 20).unwrap().unwrap();
        STEPS.with(|s| assert_eq!(*s.borrow(), ["remove", "sync", "rename", "sync"]));
    }

    #[test]
    fn excess_drops_the_oldest_across_logs_and_only_prefixes() {
        let logs = [vec![(1, 10), (5, 10), (3, 10)], vec![(2, 10), (4, 10)]];
        let run = |entries, bytes| excess(logs.iter().map(|l| l.iter().copied()), entries, bytes);
        assert_eq!(run(5, 50), [0, 0]);
        assert_eq!(run(3, 50), [1, 1]);
        assert_eq!(run(5, 29), [1, 2]);
        assert_eq!(run(0, 50), [3, 2]);
        // All in one second: the longer log gives first, never one log alone.
        let same = [vec![(7, 1); 2], vec![(7, 1); 6], vec![(7, 1); 2]];
        let run = |entries| excess(same.iter().map(|l| l.iter().copied()), entries, 100);
        assert_eq!(run(6), [0, 4, 0]);
        assert_eq!(run(3), [1, 5, 1]);
    }

    #[test]
    fn stamps_are_later_than_every_one_before() {
        let first = stamp();
        let mut last = first;
        for _ in 0..1_000 {
            let next = stamp();
            assert!(next > last);
            last = next;
        }
        // One read from disk from before the clock went back.
        stamped(last + 1_000_000);
        assert!(stamp() > last + 1_000_000);
        assert_eq!((stamp_or(0, 7), stamp_or(9, 7)), (7_000_000, 9));
    }

    #[test]
    fn a_stop_ends_the_edit_inside_a_line_of_any_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old");
        std::fs::write(&path, vec![b'x'; 4 << 20]).unwrap();
        let seen = std::cell::Cell::new(0);
        let pieces = |_: &[u8]| {
            seen.set(seen.get() + 1);
            true
        };
        let stop = || seen.get() == 1;
        assert!(edit_in_place(&path, 8, |_| Ok(None), pieces, stop).is_err());
        assert_eq!(seen.get(), 1);
        assert!(std::fs::read(&path).unwrap().iter().all(|b| *b == b'x'));
    }

    #[test]
    fn json_len_matches_serde() {
        for s in ["plain", "q\"b\\", "\u{1}\n\t\u{8}\u{7f}", "é∂ 😀"] {
            assert_eq!(json_len(s) + 2, serde_json::to_string(s).unwrap().len());
        }
    }

    #[test]
    fn the_throttle_map_is_bounded_within_one_interval() {
        let mut seen = std::collections::HashMap::new();
        for n in 0..1000 {
            assert!(throttle(&mut seen, &format!("k{n}"), n, 10_000, 100));
            assert!(seen.len() <= 100);
        }
        assert!(!throttle(&mut seen, "k999", 1000, 10_000, 100));
        assert!(throttle(&mut seen, "k999", 20_000, 10_000, 100));
    }
}
