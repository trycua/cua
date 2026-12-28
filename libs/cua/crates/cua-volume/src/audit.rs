// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The drive's audit log: one hash-chained JSON line per decision.
//!
//! Every grant, revocation, access request, refused access, blocked secret,
//! sync and lease change is a line; reads and writes by agents are lines
//! too. Each line's hash covers the previous hash, so an edited or truncated
//! log is reported by [`AuditLog::verify`] rather than shown as clean.
//!
//! Beside the log, `audit.head` says how far it goes, so a log that lost
//! whole lines at its end is reported too.
//!
//! The log is read as a stream, whatever its length, and a bad line never
//! hides the ones after it. A crash can leave the start of a line at the end
//! of the file: that event was never logged, so it is not a fault, and the
//! next append removes it and says so in a `repair` event.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead as _, BufReader, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{Error, Result, now_ms, sha256_hex};

/// The chain's first `prev`.
pub const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// The hashed part of a line (field order is the canonical form).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub seq: u64,
    pub ts_ms: u64,
    /// `user`, `agent:ada`, `space:local-work`.
    pub principal: String,
    /// `read`, `write`, `delete`, `grant`, `revoke`, `request`, `approve`,
    /// `deny`, `denied`, `secret_blocked`, `sync_in`, `sync_out`, `lease`, `repair`.
    pub action: String,
    /// The key or prefix.
    pub path: String,
    /// Free text (never file contents or secret values).
    pub detail: String,
    pub prev: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Line {
    #[serde(flatten)]
    body: Event,
    hash: String,
}

fn hash(body: &Event) -> String {
    let json = serde_json::to_string(body).expect("serializable");
    sha256_hex(format!("{}\n{json}", body.prev).as_bytes())
}

impl Line {
    fn new(body: Event) -> Line {
        Line {
            hash: hash(&body),
            body,
        }
    }

    fn intact(&self) -> bool {
        hash(&self.body) == self.hash
    }

    /// The event on `raw`. Older versions appended right after a line a
    /// crash had cut short; the whole event is then the end of that line.
    fn parse(raw: &[u8]) -> Option<Line> {
        if let Ok(l) = serde_json::from_slice(raw) {
            return Some(l);
        }
        // Unescaped quotes: this cannot be inside an event's own text.
        const START: &[u8] = b"{\"seq\":";
        let at = raw.windows(START.len()).rposition(|w| w == START)?;
        serde_json::from_slice(&raw[at..]).ok().filter(Line::intact)
    }
}

/// What a pass over the log found.
struct Pass {
    /// The newest event's `seq` and hash.
    last: (u64, String),
    /// `Err` names the first bad line.
    verdict: std::result::Result<(), String>,
    /// Bytes up to the end of the last whole line.
    whole: u64,
    /// The end of the log a crash cut short.
    torn: Vec<u8>,
    /// Events that were logged after the newest one here.
    missing: u64,
}

/// An append-only, hash-chained log file.
#[derive(Clone, Debug)]
pub struct AuditLog {
    path: PathBuf,
}

impl AuditLog {
    pub fn new(path: impl Into<PathBuf>) -> AuditLog {
        AuditLog { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// What the last append left: the newest event's `seq` and hash, and the
    /// log's length.
    fn head(&self) -> Option<(u64, String, u64)> {
        let b = fs::read(self.path.with_extension("head")).ok()?;
        serde_json::from_slice(&b).ok()
    }

    /// Reads the log from the start, handing every intact event to `each`,
    /// and checks that it goes as far as the last append did.
    fn pass(&self, each: impl FnMut(Event)) -> Result<Pass> {
        // Before the log: an append writes the log first, so the log is never
        // behind a head read this early.
        let written = self.head().map_or(0, |(seq, _, _)| seq);
        let mut out = self.read(each)?;
        out.missing = written.saturating_sub(out.last.0);
        if out.missing > 0 && out.verdict.is_ok() {
            out.verdict = Err(format!("{} events missing at the end", out.missing));
        }
        Ok(out)
    }

    fn read(&self, mut each: impl FnMut(Event)) -> Result<Pass> {
        let mut out = Pass {
            last: (0, GENESIS.into()),
            verdict: Ok(()),
            whole: 0,
            torn: vec![],
            missing: 0,
        };
        let mut log = match File::open(&self.path) {
            Ok(f) => BufReader::new(f),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e.into()),
        };
        let mut raw = vec![];
        for n in 1u64.. {
            raw.clear();
            let len = log.read_until(b'\n', &mut raw)? as u64;
            if len == 0 {
                break;
            }
            let ended = raw.last() == Some(&b'\n');
            let line = Line::parse(&raw);
            if !ended && line.is_none() {
                out.torn = raw;
                break;
            }
            out.whole += len;
            let bad = match line {
                None if raw.trim_ascii().is_empty() => None,
                None => Some("malformed"),
                Some(l) => {
                    let bad = if l.body.prev != out.last.1 {
                        Some("chain broken")
                    } else if !l.intact() {
                        Some("altered")
                    } else {
                        None
                    };
                    let intact = l.intact();
                    out.last = (l.body.seq, l.hash);
                    if intact {
                        each(l.body);
                    }
                    bad
                }
            };
            if let Some(bad) = bad
                && out.verdict.is_ok()
            {
                out.verdict = Err(format!("line {n}: {bad}"));
            }
        }
        Ok(out)
    }

    /// Makes the end of the log a place to append to: the end of a line.
    /// Returns the newest event's `seq` and hash, and what was wrong with it.
    fn mend(&self) -> Result<((u64, String), Option<String>)> {
        let found = self.pass(|_| ())?;
        let mut wrong = vec![];
        if found.missing > 0 {
            wrong.push(format!("{} events were missing here", found.missing));
        }
        if !found.torn.is_empty() {
            OpenOptions::new()
                .write(true)
                .open(&self.path)?
                .set_len(found.whole)?;
            wrong.push(format!(
                "removed {} bytes of a line cut short, sha256 {}",
                found.torn.len(),
                sha256_hex(&found.torn)
            ));
        }
        let wrong = Some(wrong.join("; ")).filter(|w| !w.is_empty());
        Ok((found.last, wrong))
    }

    /// Appends one event (under an exclusive lock across processes).
    pub fn append(&self, principal: &str, action: &str, path: &str, detail: &str) -> Result<()> {
        cua_home::guard_write(&self.path)?;
        if let Some(dir) = self.path.parent() {
            crate::create_private_dir(dir)?;
        }
        let lock_path = self.path.with_extension("lock");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)?;
        lock.lock()?;
        // The head sidecar makes an append O(1); it is trusted only while the
        // log's length is the one it recorded (anything else rescans).
        let len = fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        let cached = self.head().filter(|(_, _, l)| *l == len);
        let ((mut seq, mut prev), repaired) = match cached {
            Some((seq, hash, _)) => ((seq, hash), None),
            None => self.mend()?,
        };
        let repair = repaired
            .as_deref()
            .map(|what| ("volume", "repair", "audit.jsonl", what));
        let mut text = vec![];
        // A crash after a line's last byte but before its newline.
        if !self.ends_in_newline()? {
            text.push(b'\n');
        }
        for (principal, action, path, detail) in repair
            .into_iter()
            .chain([(principal, action, path, detail)])
        {
            let line = Line::new(Event {
                seq: seq + 1,
                ts_ms: now_ms(),
                principal: principal.into(),
                action: action.into(),
                path: path.into(),
                detail: detail.chars().take(500).collect(),
                prev,
            });
            serde_json::to_writer(&mut text, &line)?;
            text.push(b'\n');
            (seq, prev) = (line.body.seq, line.hash);
        }
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        f.write_all(&text)?;
        f.sync_data()?;
        let len = f.metadata()?.len();
        let head_path = self.path.with_extension("head");
        let _ = fs::write(head_path, serde_json::to_vec(&(seq, &prev, len))?);
        Ok(())
    }

    /// Whether the log is empty or its last line is finished.
    fn ends_in_newline(&self) -> Result<bool> {
        let mut f = match File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
            Err(e) => return Err(e.into()),
        };
        if f.metadata()?.len() == 0 {
            return Ok(true);
        }
        f.seek(SeekFrom::End(-1))?;
        let mut last = [0u8];
        f.read_exact(&mut last)?;
        Ok(last == *b"\n")
    }

    /// The newest `limit` events, newest first, and whether the whole chain
    /// verified (`Err` names the first bad line). Events after a bad line
    /// are there too; an altered one is not.
    pub fn tail(&self, limit: usize) -> Result<(Vec<Event>, std::result::Result<(), String>)> {
        let mut newest = std::collections::VecDeque::new();
        let found = self.pass(|event| {
            newest.push_front(event);
            newest.truncate(limit.max(1));
        })?;
        Ok((newest.into(), found.verdict))
    }

    /// Verifies the chain.
    pub fn verify(&self) -> Result<()> {
        self.tail(1)?.1.map_err(Error::Backend)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chains_and_detects_edits() {
        let dir = tempfile::tempdir().unwrap();
        let log = AuditLog::new(dir.path().join("audit.jsonl"));
        assert!(log.tail(5).unwrap().0.is_empty());
        log.append("user", "grant", "agents/bob/", "agent:ada r")
            .unwrap();
        log.append("agent:ada", "read", "agents/bob/x", "").unwrap();
        log.append("agent:ada", "denied", "agents/carol/x", "read")
            .unwrap();
        let (tail, ok) = log.tail(2).unwrap();
        assert!(ok.is_ok());
        assert_eq!(tail.len(), 2);
        assert_eq!(tail[0].action, "denied");
        assert_eq!(tail[0].seq, 3);
        let text = std::fs::read_to_string(log.path()).unwrap();
        std::fs::write(log.path(), text.replace("carol", "bob")).unwrap();
        assert!(log.verify().unwrap_err().to_string().contains("altered"));
        let lines: Vec<&str> = text.lines().collect();
        std::fs::write(log.path(), format!("{}\n{}\n", lines[0], lines[2])).unwrap();
        assert!(
            log.verify()
                .unwrap_err()
                .to_string()
                .contains("chain broken")
        );
    }

    /// Whole lines taken off the end leave a chain that is intact as far as
    /// it goes. That is reported, and the next append says so for good.
    #[test]
    fn events_removed_from_the_end_are_noticed() {
        for keep in [2, 0] {
            let dir = tempfile::tempdir().unwrap();
            let log = AuditLog::new(dir.path().join("audit.jsonl"));
            for action in ["one", "two", "three"] {
                log.append("user", action, "", "").unwrap();
            }
            let text = fs::read_to_string(log.path()).unwrap();
            let kept: String = text.split_inclusive('\n').take(keep).collect();
            fs::write(log.path(), kept).unwrap();
            let missing = 3 - keep;
            let (_, verdict) = log.tail(9).unwrap();
            assert_eq!(verdict, Err(format!("{missing} events missing at the end")));
            log.append("user", "four", "", "").unwrap();
            let (tail, verdict) = log.tail(2).unwrap();
            assert_eq!((actions(&tail), verdict), (vec!["four", "repair"], Ok(())));
            let what = format!("{missing} events were missing here");
            assert_eq!(tail[1].detail, what);
        }
    }

    fn actions(events: &[Event]) -> Vec<&str> {
        events.iter().map(|e| e.action.as_str()).collect()
    }

    fn cut_short(log: &AuditLog, tail: &[u8]) {
        let mut f = OpenOptions::new().append(true).open(log.path()).unwrap();
        f.write_all(tail).unwrap();
    }

    #[test]
    fn a_long_log_still_shows_what_is_new() {
        let dir = tempfile::tempdir().unwrap();
        let log = AuditLog::new(dir.path().join("audit.jsonl"));
        let mut out = std::io::BufWriter::new(File::create(log.path()).unwrap());
        let mut prev = GENESIS.to_string();
        const LINES: u64 = 500_050;
        for seq in 1..=LINES {
            let line = Line::new(Event {
                seq,
                ts_ms: 0,
                principal: "user".into(),
                action: "read".into(),
                path: "p".into(),
                detail: String::new(),
                prev,
            });
            serde_json::to_writer(&mut out, &line).unwrap();
            out.write_all(b"\n").unwrap();
            prev = line.hash;
        }
        out.into_inner().unwrap();
        // No head sidecar: the append finds the end by itself.
        log.append("user", "grant", "p", "").unwrap();
        let (tail, verdict) = log.tail(2).unwrap();
        assert_eq!(verdict, Ok(()));
        assert_eq!(actions(&tail), ["grant", "read"]);
        assert_eq!(tail[0].seq, LINES + 1);
    }

    #[test]
    fn a_line_cut_short_is_removed_by_the_next_append() {
        let dir = tempfile::tempdir().unwrap();
        for torn in [&b"{\"seq\":3,\"ts_ms\":1,\"prin"[..], b"\0\0\0\0", b"\xff"] {
            let log = AuditLog::new(dir.path().join(sha256_hex(torn)).join("audit.jsonl"));
            log.append("user", "one", "", "").unwrap();
            log.append("user", "two", "", "").unwrap();
            cut_short(&log, torn);
            let (tail, verdict) = log.tail(9).unwrap();
            assert_eq!((actions(&tail), verdict), (vec!["two", "one"], Ok(())));
            log.append("user", "three", "", "").unwrap();
            log.append("user", "four", "", "").unwrap();
            let (tail, verdict) = log.tail(9).unwrap();
            assert_eq!(verdict, Ok(()));
            assert_eq!(actions(&tail), ["four", "three", "repair", "two", "one"]);
            assert!(tail[2].detail.contains(&format!("{} bytes", torn.len())));
        }
    }

    #[test]
    fn a_line_without_its_newline_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let log = AuditLog::new(dir.path().join("audit.jsonl"));
        log.append("user", "one", "", "").unwrap();
        let len = fs::metadata(log.path()).unwrap().len();
        let f = OpenOptions::new().write(true).open(log.path()).unwrap();
        f.set_len(len - 1).unwrap();
        log.append("user", "two", "", "").unwrap();
        let (tail, verdict) = log.tail(9).unwrap();
        assert_eq!((actions(&tail), verdict), (vec!["two", "one"], Ok(())));
    }

    /// What an older version left: the next event on the cut line.
    #[test]
    fn an_event_appended_to_a_cut_line_is_not_lost() {
        let dir = tempfile::tempdir().unwrap();
        let log = AuditLog::new(dir.path().join("audit.jsonl"));
        for action in ["one", "two", "three"] {
            log.append("user", action, "", "{\"seq\":").unwrap();
        }
        let text = fs::read_to_string(log.path()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let glued = format!(
            "{}\n{}{}\n{}\n",
            lines[0],
            &lines[1][..40],
            lines[1],
            lines[2]
        );
        fs::write(log.path(), glued).unwrap();
        let (tail, verdict) = log.tail(9).unwrap();
        assert_eq!(verdict, Ok(()));
        assert_eq!(actions(&tail), ["three", "two", "one"]);
    }

    #[test]
    fn a_bad_line_is_reported_and_hides_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let log = AuditLog::new(dir.path().join("audit.jsonl"));
        for action in ["one", "two", "three"] {
            log.append("user", action, "", "").unwrap();
        }
        let text = fs::read_to_string(log.path()).unwrap();
        for (from, to, bad, seen) in [
            (
                "two",
                "2wo",
                "line 2: altered",
                vec!["four", "three", "one"],
            ),
            (
                "{\"seq\":2",
                "{\"seq\"",
                "line 2: malformed",
                vec!["four", "three", "one"],
            ),
        ] {
            // The three events again, with nothing said about a fourth.
            let _ = fs::remove_file(log.path().with_extension("head"));
            fs::write(log.path(), text.replace(from, to)).unwrap();
            log.append("user", "four", "", "").unwrap();
            let (tail, verdict) = log.tail(9).unwrap();
            assert_eq!(verdict, Err(bad.to_string()));
            assert_eq!(actions(&tail), seen);
        }
    }
}
