//! The host's job ledger: an append-only JSON-lines file of job records
//! (`<dir>/ledger.jsonl`) plus `<dir>/meta.json` (the ledger id and the
//! runner's epoch).
//!
//! One writer thread owns the file. It takes batches of records, gives
//! each the next sequence number, appends them, syncs once per group
//! (group commit), and only then publishes them to the in-memory change
//! feed, in sequence order, so a reader of the feed never sees a record
//! the disk does not have (unless the write failed and the batch said a
//! failed write may still be published: a job's result is reported even
//! when the disk is full; its acceptance is not).
//!
//! A write that fails part-way is cut back to the last whole line, so the
//! file never holds a torn record. What was published without being written
//! is kept and written again until it is (with nothing else to write, every
//! [`RETRY`]), which is also how the ledger notices that the disk works
//! again. Opening the ledger compacts it, and so does the writer once it
//! has grown enough: the latest record of each job, without the ended ones
//! older than the retention.

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::model::{HostJobState, now_ms};

/// One job's record as the ledger and the feed keep it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRecord {
    /// The job.
    pub job_id: String,
    /// The newest attempt seen.
    pub attempt: u32,
    /// Its state.
    pub state: StateWord,
    /// Exit code of the command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Ran out of time.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub timed_out: bool,
    /// Tail of stdout.
    #[serde(default, with = "b64", skip_serializing_if = "Vec::is_empty")]
    pub stdout: Vec<u8>,
    /// Tail of stderr.
    #[serde(default, with = "b64", skip_serializing_if = "Vec::is_empty")]
    pub stderr: Vec<u8>,
    /// The result file.
    #[serde(default, with = "b64", skip_serializing_if = "Vec::is_empty")]
    pub result: Vec<u8>,
    /// What went wrong.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// Ledger sequence number (set by the writer).
    #[serde(default)]
    pub seq: u64,
    /// The Space's name on this host.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub space: String,
    /// Accepted (host clock, Unix ms).
    #[serde(default)]
    pub accepted_at_ms: i64,
    /// Ended (0 while running).
    #[serde(default)]
    pub finished_at_ms: i64,
    /// Space create, command, Space delete (ms).
    #[serde(default)]
    pub create_ms: u32,
    /// Command run time (ms).
    #[serde(default)]
    pub run_ms: u32,
    /// Space delete time (ms).
    #[serde(default)]
    pub delete_ms: u32,
    /// Output was cut to its tail.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// Reserved CPU (thousandths), while running.
    #[serde(default)]
    pub millicpus: u32,
    /// Reserved memory (MiB), while running.
    #[serde(default)]
    pub memory_mb: u64,
    /// The kind it asked for (empty: auto).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    /// Who delivered it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub scheduler: String,
}

/// [`HostJobState`] as it is stored (a default for `Default`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StateWord(pub HostJobState);

impl Default for StateWord {
    fn default() -> Self {
        Self(HostJobState::Running)
    }
}

impl JobRecord {
    /// The state.
    pub fn state(&self) -> HostJobState {
        self.state.0
    }

    /// Bytes of output held.
    pub fn output_bytes(&self) -> usize {
        self.stdout.len() + self.stderr.len() + self.result.len()
    }

    /// The record on the wire.
    pub fn to_pb(&self, with_output: bool) -> cua_proto::env::v1::HostJob {
        cua_proto::env::v1::HostJob {
            job_id: self.job_id.clone(),
            attempt: self.attempt,
            state: self.state().as_str().into(),
            exit_code: self.exit_code,
            timed_out: self.timed_out,
            stdout: if with_output {
                self.stdout.clone()
            } else {
                vec![]
            },
            stderr: if with_output {
                self.stderr.clone()
            } else {
                vec![]
            },
            result: if with_output {
                self.result.clone()
            } else {
                vec![]
            },
            error: self.error.clone(),
            seq: self.seq,
            space: if self.space.is_empty() {
                String::new()
            } else {
                format!("local:{}", self.space)
            },
            accepted_at_ms: self.accepted_at_ms,
            finished_at_ms: self.finished_at_ms,
            create_ms: self.create_ms,
            run_ms: self.run_ms,
            delete_ms: self.delete_ms,
            truncated: self.truncated,
        }
    }
}

pub(crate) mod b64 {
    use base64::Engine as _;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&base64::engine::general_purpose::STANDARD.encode(v))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        base64::engine::general_purpose::STANDARD
            .decode(s)
            .map_err(serde::de::Error::custom)
    }
}

/// `<dir>/meta.json`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Meta {
    /// Random when the ledger is created.
    pub ledger_id: String,
    /// One more on every open.
    pub epoch: u64,
    /// The newest sequence number ever issued, as of the last open. Expired
    /// records leave the file when it is compacted, so the file alone
    /// would let the numbering start again below a coordinator's feed
    /// cursor, and that coordinator would never see another record.
    #[serde(default)]
    pub last_seq: u64,
}

/// What [`load`] found.
pub struct Loaded {
    /// The ledger's identity, with this open's epoch.
    pub meta: Meta,
    /// The latest record of each job kept, in sequence order.
    pub records: Vec<JobRecord>,
    /// The newest sequence number on disk.
    pub last_seq: u64,
}

/// The ledger file.
pub fn ledger_path(dir: &Path) -> PathBuf {
    dir.join("ledger.jsonl")
}

fn meta_path(dir: &Path) -> PathBuf {
    dir.join("meta.json")
}

/// Reads (and compacts) the ledger in `dir`, creating it when missing, and
/// counts this open in its epoch.
pub fn load(dir: &Path, retention: Duration) -> std::io::Result<Loaded> {
    // Every account's jobs and what they printed: for the host's own user.
    crate::jobdir::create_with(dir, 0o700)?;
    let path = ledger_path(dir);
    let mut meta: Meta = std::fs::read(meta_path(dir))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .filter(|m: &Meta| !m.ledger_id.is_empty())
        .unwrap_or_else(|| Meta {
            ledger_id: format!("{:016x}", rand::random::<u64>()),
            epoch: 0,
            last_seq: 0,
        });
    meta.epoch += 1;
    let regular = std::fs::metadata(&path).is_ok_and(|m| m.is_file());
    let contents = if regular {
        read(&path)?
    } else {
        Contents::default()
    };
    let last_seq = contents.last_seq.max(meta.last_seq);
    meta.last_seq = last_seq;
    write_atomic(&meta_path(dir), &serde_json::to_vec(&meta)?)?;
    let (lines, whole) = (contents.lines, !contents.torn);
    let records = contents.kept(retention, None);
    // Compact when it pays: superseded, expired or unreadable lines. A last
    // line without its end is written again, or the next record would be
    // glued to it and both lost.
    if regular && (lines > records.len() || !whole) {
        write_atomic(&path, &json_lines(&records)?)?;
    }
    Ok(Loaded {
        meta,
        records,
        last_seq,
    })
}

/// What a ledger file holds.
#[derive(Default)]
struct Contents {
    /// The latest record of each job.
    latest: HashMap<String, JobRecord>,
    last_seq: u64,
    lines: usize,
    /// The last line has no end.
    torn: bool,
}

impl Contents {
    /// The records to keep, in sequence order: all but the ended ones older
    /// than `retention` (`newest` is kept whatever its age).
    fn kept(self, retention: Duration, newest: Option<u64>) -> Vec<JobRecord> {
        let cutoff = now_ms() - retention.as_millis() as i64;
        let mut records: Vec<JobRecord> = self
            .latest
            .into_values()
            .filter(|r| {
                let expired =
                    r.state().is_terminal() && r.finished_at_ms > 0 && r.finished_at_ms < cutoff;
                !expired || newest == Some(r.seq)
            })
            .collect();
        records.sort_by_key(|r| r.seq);
        records
    }
}

fn read(path: &Path) -> std::io::Result<Contents> {
    let f = std::fs::File::open(path)?;
    #[cfg(unix)]
    {
        // An older version made it readable to others.
        use std::os::unix::fs::PermissionsExt as _;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    let mut c = Contents::default();
    // Bytes, not text: a damaged line costs that line, never the records
    // after it.
    let mut reader = std::io::BufReader::new(f);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(c);
        }
        c.lines += 1;
        c.torn = !line.ends_with(b"\n");
        let Ok(rec) = serde_json::from_slice::<JobRecord>(&line) else {
            tracing::warn!(path = %path.display(), "skipped an unreadable job ledger line");
            continue;
        };
        c.last_seq = c.last_seq.max(rec.seq);
        match c.latest.get(&rec.job_id) {
            Some(old) if old.seq > rec.seq => {}
            _ => {
                c.latest.insert(rec.job_id.clone(), rec);
            }
        }
    }
}

fn json_lines<'a>(records: impl IntoIterator<Item = &'a JobRecord>) -> serde_json::Result<Vec<u8>> {
    let mut buf = Vec::new();
    for r in records {
        serde_json::to_writer(&mut buf, r)?;
        buf.push(b'\n');
    }
    Ok(buf)
}

fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    {
        let _ = std::fs::remove_file(&tmp);
        let mut f = crate::jobdir::private_file()
            .create_new(true)
            .write(true)
            .open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

/// Records to append as one group.
pub(crate) struct Batch {
    pub records: Vec<JobRecord>,
    /// Publish only if the write succeeded (an acceptance); otherwise
    /// publish either way (a result).
    pub durable_required: bool,
    pub done: tokio::sync::oneshot::Sender<Result<Vec<u64>, String>>,
}

/// Where the writer publishes: called under no lock of the writer's own,
/// in sequence order, after the write (or its failure).
pub(crate) type Publish = Arc<dyn Fn(Vec<JobRecord>, Option<String>) + Send + Sync>;

/// How often a ledger that could not be written is tried again when there is
/// nothing new to write.
const RETRY: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 2000 });

/// The writer compacts a file larger than this, and then again each time it
/// has doubled: a host that runs for months keeps what its retention says,
/// not every record and output it ever wrote.
const COMPACT_OVER: u64 = if cfg!(test) {
    16 * 1024
} else {
    64 * 1024 * 1024
};

/// What an idle retry writes (and takes back) to see whether the disk takes
/// data again, when every record that failed was refused.
const PROBE_BYTES: usize = 64 * 1024;

/// The ledger file as its writer sees it.
struct LedgerFile {
    path: PathBuf,
    file: std::fs::File,
    retention: Duration,
    /// Compact once the file is larger than this.
    compact_over: u64,
    /// The latest record of each job that was published but is not on disk.
    unwritten: HashMap<String, JobRecord>,
}

impl LedgerFile {
    fn open(path: PathBuf, retention: Duration) -> std::io::Result<Self> {
        Ok(Self {
            file: Self::open_file(&path)?,
            path,
            retention,
            compact_over: COMPACT_OVER,
            unwritten: HashMap::new(),
        })
    }

    fn open_file(path: &Path) -> std::io::Result<std::fs::File> {
        crate::jobdir::private_file()
            .create(true)
            .append(true)
            .open(path)
    }

    /// Opens the file again when its path names another one now (it was
    /// compacted, deleted, or its disk was replaced): records written to the
    /// old one would be lost.
    fn follow_path(&mut self) -> std::io::Result<()> {
        let same = match std::fs::metadata(&self.path) {
            #[cfg(unix)]
            Ok(at) => {
                use std::os::unix::fs::MetadataExt as _;
                let open = self.file.metadata()?;
                (at.dev(), at.ino()) == (open.dev(), open.ino())
            }
            #[cfg(not(unix))]
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(e),
        };
        if !same {
            self.file = Self::open_file(&self.path)?;
        }
        Ok(())
    }

    /// Writes what an earlier write left out, then `group`. When it fails,
    /// the records of `group` that are published all the same are kept for
    /// the next write.
    fn write(&mut self, group: &[Batch]) -> std::io::Result<()> {
        let records = group.iter().flat_map(|b| &b.records);
        let written = json_lines(self.unwritten.values().chain(records))
            .map_err(std::io::Error::from)
            .and_then(|buf| {
                self.follow_path()?;
                append(&mut self.file, &buf)
            });
        match &written {
            Ok(()) => self.unwritten.clear(),
            Err(_) => {
                for r in group
                    .iter()
                    .filter(|b| !b.durable_required)
                    .flat_map(|b| &b.records)
                {
                    self.unwritten.insert(r.job_id.clone(), r.clone());
                }
            }
        }
        written
    }

    /// After a failure, with nothing new to write.
    fn retry(&mut self) -> std::io::Result<()> {
        if !self.unwritten.is_empty() {
            return self.write(&[]);
        }
        self.follow_path()?;
        let mut probe = vec![b' '; PROBE_BYTES];
        probe.push(b'\n');
        let before = self.file.metadata()?.len();
        append(&mut self.file, &probe)?;
        self.file.set_len(before)
    }

    /// Compacts the file when it has grown enough. `last_seq` is the newest
    /// number issued: its record stays whatever its age, because the next
    /// open numbers on from the file.
    fn compact_if_large(&mut self, last_seq: u64) {
        let size = |f: &std::fs::File| f.metadata().map_or(0, |m| m.len());
        let before = size(&self.file);
        if before <= self.compact_over {
            return;
        }
        let compacted = read(&self.path).and_then(|c| {
            write_atomic(
                &self.path,
                &json_lines(&c.kept(self.retention, Some(last_seq)))?,
            )?;
            self.follow_path()
        });
        if let Err(e) = compacted {
            // The file is as it was; it is tried again once it has doubled.
            tracing::warn!(path = %self.path.display(), "could not compact the job ledger: {e}");
        }
        self.compact_over = size(&self.file).saturating_mul(2).max(COMPACT_OVER);
    }
}

/// The writer thread's handle.
#[derive(Clone)]
pub(crate) struct Writer {
    tx: std::sync::mpsc::Sender<Batch>,
    last_error: Arc<Mutex<Option<String>>>,
}

impl Writer {
    /// Starts the writer for `dir`'s ledger, numbering from `last_seq + 1`.
    /// Ended records older than `retention` leave the file as it is compacted.
    pub fn start(
        dir: &Path,
        last_seq: u64,
        retention: Duration,
        publish: Publish,
    ) -> std::io::Result<Self> {
        let mut file = LedgerFile::open(ledger_path(dir), retention)?;
        let (tx, rx) = std::sync::mpsc::channel::<Batch>();
        let last_error = Arc::new(Mutex::new(None));
        let errors = last_error.clone();
        std::thread::Builder::new()
            .name("cua-job-ledger".into())
            .spawn(move || {
                let mut seq = last_seq;
                let mut failing = false;
                loop {
                    let first = if failing {
                        rx.recv_timeout(RETRY)
                    } else {
                        rx.recv()
                            .map_err(|_| std::sync::mpsc::RecvTimeoutError::Disconnected)
                    };
                    let first = match first {
                        Ok(b) => b,
                        Err(end) => {
                            if failing && file.retry().is_ok() {
                                failing = false;
                                *errors.lock().expect("ledger error") = None;
                                tracing::info!(path = %file.path.display(), "the job ledger is written again");
                            }
                            if end == std::sync::mpsc::RecvTimeoutError::Disconnected {
                                return;
                            }
                            continue;
                        }
                    };
                    let mut group = vec![first];
                    while group.len() < 256 {
                        match rx.try_recv() {
                            Ok(b) => group.push(b),
                            Err(_) => break,
                        }
                    }
                    let mut seqs: Vec<Vec<u64>> = Vec::with_capacity(group.len());
                    for b in &mut group {
                        let mut mine = Vec::with_capacity(b.records.len());
                        for r in &mut b.records {
                            seq += 1;
                            r.seq = seq;
                            mine.push(seq);
                        }
                        seqs.push(mine);
                    }
                    let failure = file
                        .write(&group)
                        .err()
                        .map(|e| format!("this host's job ledger: {e}"));
                    failing = failure.is_some();
                    *errors.lock().expect("ledger error") = failure.clone();
                    if let Some(f) = &failure {
                        tracing::warn!(path = %file.path.display(), "{f}");
                    }
                    for (b, mine) in group.into_iter().zip(seqs) {
                        let ok = failure.is_none();
                        if ok || !b.durable_required {
                            publish(b.records, failure.clone());
                        }
                        let _ = b.done.send(if ok {
                            Ok(mine)
                        } else {
                            Err(failure.clone().unwrap_or_default())
                        });
                    }
                    if !failing {
                        file.compact_if_large(seq);
                    }
                }
            })?;
        Ok(Self { tx, last_error })
    }

    /// Appends `records` (numbered by the writer) and waits for the write.
    pub async fn append(
        &self,
        records: Vec<JobRecord>,
        durable_required: bool,
    ) -> Result<Vec<u64>, String> {
        let (done, rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(Batch {
                records,
                durable_required,
                done,
            })
            .map_err(|_| "the job ledger writer stopped".to_string())?;
        rx.await
            .map_err(|_| "the job ledger writer stopped".to_string())?
    }

    /// The last write's failure, until a write (or a retry) succeeds.
    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().expect("ledger error").clone()
    }
}

#[cfg(test)]
impl Writer {
    /// Puts a test between the runner and this writer: every batch waits in
    /// the receiver until the test hands it to the returned sender (this
    /// writer) or fails it through its `done`.
    pub fn intercept(
        self,
    ) -> (
        Self,
        std::sync::mpsc::Receiver<Batch>,
        std::sync::mpsc::Sender<Batch>,
    ) {
        let (tx, batches) = std::sync::mpsc::channel();
        let last_error = self.last_error;
        (Self { tx, last_error }, batches, self.tx)
    }
}

/// Appends `buf` and syncs it; on failure cuts the file back to where it
/// was, so no torn line stays.
fn append(file: &mut std::fs::File, buf: &[u8]) -> std::io::Result<()> {
    if buf.is_empty() {
        return Ok(());
    }
    let regular = file.metadata().map(|m| m.is_file()).unwrap_or(false);
    let before = if regular { file.metadata()?.len() } else { 0 };
    let r = file.write_all(buf).and_then(|_| file.sync_data());
    if r.is_err() && regular {
        let _ = file.set_len(before);
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEEP: Duration = Duration::from_secs(3600);

    fn rec(id: &str, state: HostJobState, finished: i64) -> JobRecord {
        JobRecord {
            job_id: id.into(),
            attempt: 1,
            state: StateWord(state),
            finished_at_ms: finished,
            stdout: b"out".to_vec(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn records_survive_a_reopen_and_compact() {
        let dir = tempfile::tempdir().unwrap();
        let l = load(dir.path(), Duration::from_secs(3600)).unwrap();
        assert_eq!((l.meta.epoch, l.last_seq, l.records.len()), (1, 0, 0));
        let id = l.meta.ledger_id.clone();
        let published = Arc::new(Mutex::new(Vec::new()));
        let p = published.clone();
        let w = Writer::start(
            dir.path(),
            0,
            KEEP,
            Arc::new(move |r, _| p.lock().unwrap().extend(r)),
        )
        .unwrap();
        let seqs = w
            .append(
                vec![
                    rec("a", HostJobState::Running, 0),
                    rec("b", HostJobState::Running, 0),
                ],
                true,
            )
            .await
            .unwrap();
        assert_eq!(seqs, vec![1, 2]);
        w.append(vec![rec("a", HostJobState::Succeeded, now_ms())], false)
            .await
            .unwrap();
        // An ended job older than the retention is dropped on open.
        w.append(vec![rec("old", HostJobState::Failed, 1)], false)
            .await
            .unwrap();
        assert_eq!(published.lock().unwrap().len(), 4);
        drop(w);
        let l = load(dir.path(), Duration::from_secs(3600)).unwrap();
        assert_eq!(l.meta.ledger_id, id);
        assert_eq!(l.meta.epoch, 2);
        assert_eq!(l.last_seq, 4);
        let got: Vec<(String, HostJobState, u64)> = l
            .records
            .iter()
            .map(|r| (r.job_id.clone(), r.state(), r.seq))
            .collect();
        assert_eq!(
            got,
            vec![
                ("b".into(), HostJobState::Running, 2),
                ("a".into(), HostJobState::Succeeded, 3)
            ]
        );
        assert_eq!(l.records[1].stdout, b"out");
        let lines = std::fs::read_to_string(ledger_path(dir.path())).unwrap();
        assert_eq!(lines.lines().count(), 2, "compacted");
        // Numbering never goes back below what a coordinator may have read:
        // the expired record (seq 4) is gone, the next open still says 4.
        let l = load(dir.path(), Duration::from_secs(3600)).unwrap();
        assert_eq!(l.last_seq, 4);
        std::fs::write(ledger_path(dir.path()), b"").unwrap();
        let l = load(dir.path(), Duration::from_secs(3600)).unwrap();
        assert_eq!(l.last_seq, 4, "even with the file emptied");
    }

    /// Every account's jobs are in it: only the host's user reads it, one an
    /// older version left included.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_ledger_is_its_users_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let set = |p: &Path, m| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
        };
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("jobs");
        for _ in 0..2 {
            load(&dir, Duration::from_secs(60)).unwrap();
            let w = Writer::start(&dir, 0, KEEP, Arc::new(|_, _| ())).unwrap();
            w.append(vec![rec("a", HostJobState::Running, 0)], true)
                .await
                .unwrap();
            drop(w);
            assert_eq!(mode(&dir), 0o700);
            assert_eq!(mode(&ledger_path(&dir)), 0o600);
            assert_eq!(mode(&meta_path(&dir)), 0o600);
            set(&dir, 0o755);
            set(&ledger_path(&dir), 0o644);
        }
    }

    /// A full disk: the write fails, an acceptance is not published, a
    /// result is, and the file holds no torn line.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_full_disk_refuses_acceptances_but_reports_results() {
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/dev/full", ledger_path(dir.path())).unwrap();
        let l = load(dir.path(), Duration::from_secs(60)).unwrap();
        let published = Arc::new(Mutex::new(Vec::new()));
        let p = published.clone();
        let w = Writer::start(
            dir.path(),
            l.last_seq,
            KEEP,
            Arc::new(move |r, e: Option<String>| {
                assert!(e.is_some());
                p.lock().unwrap().extend(r)
            }),
        )
        .unwrap();
        let e = w
            .append(vec![rec("a", HostJobState::Running, 0)], true)
            .await
            .unwrap_err();
        assert!(e.contains("No space left"), "{e}");
        assert!(published.lock().unwrap().is_empty());
        assert!(w.last_error().is_some());
        w.append(vec![rec("b", HostJobState::Succeeded, now_ms())], false)
            .await
            .unwrap_err();
        assert_eq!(published.lock().unwrap().len(), 1);
    }

    /// A damaged line costs that line only: the records after it stay (what
    /// fences old attempts and holds results).
    #[test]
    fn a_damaged_line_does_not_lose_the_records_after_it() {
        let dir = tempfile::tempdir().unwrap();
        load(dir.path(), Duration::from_secs(3600)).unwrap();
        let line = |id: &str, seq| {
            let mut r = rec(id, HostJobState::Running, 0);
            r.seq = seq;
            let mut l = serde_json::to_vec(&r).unwrap();
            l.push(b'\n');
            l
        };
        let mut file = line("a", 1);
        file.extend(b"{\"job_id\":\"\xff\xfe\"}\n");
        file.extend(line("b", 3));
        std::fs::write(ledger_path(dir.path()), file).unwrap();
        for _ in 0..2 {
            let l = load(dir.path(), Duration::from_secs(3600)).unwrap();
            let ids: Vec<&str> = l.records.iter().map(|r| r.job_id.as_str()).collect();
            assert_eq!((ids, l.last_seq), (vec!["a", "b"], 3));
        }
    }

    /// A last line cut before its newline does not swallow the next record.
    #[tokio::test]
    async fn a_last_line_without_its_end_does_not_swallow_the_next_record() {
        let dir = tempfile::tempdir().unwrap();
        load(dir.path(), Duration::from_secs(3600)).unwrap();
        let mut r = rec("a", HostJobState::Running, 0);
        r.seq = 1;
        std::fs::write(ledger_path(dir.path()), serde_json::to_vec(&r).unwrap()).unwrap();
        let l = load(dir.path(), Duration::from_secs(3600)).unwrap();
        let w = Writer::start(dir.path(), l.last_seq, KEEP, Arc::new(|_, _| ())).unwrap();
        w.append(vec![rec("b", HostJobState::Running, 0)], true)
            .await
            .unwrap();
        let l = load(dir.path(), Duration::from_secs(3600)).unwrap();
        let ids: Vec<&str> = l.records.iter().map(|r| r.job_id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
    }

    /// A FIFO nobody reads any more: opened like a file, every write fails.
    #[cfg(unix)]
    fn broken_ledger(dir: &Path) {
        use std::os::unix::ffi::OsStrExt as _;
        let path = std::ffi::CString::new(ledger_path(dir).as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    }

    #[cfg(unix)]
    fn fifo_reader(dir: &Path) -> std::fs::File {
        use std::os::unix::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(ledger_path(dir))
            .unwrap()
    }

    /// The disk fails for a while and works again: the host stops saying so
    /// without having to accept a job first, and the result it reported
    /// meanwhile is on disk, so a restart does not lose it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_ledger_that_works_again_writes_what_it_missed() {
        let dir = tempfile::tempdir().unwrap();
        broken_ledger(dir.path());
        let reader = fifo_reader(dir.path());
        let w = Writer::start(dir.path(), 0, KEEP, Arc::new(|_, _| ())).unwrap();
        drop(reader);
        w.append(vec![rec("refused", HostJobState::Running, 0)], true)
            .await
            .unwrap_err();
        w.append(vec![rec("a", HostJobState::Succeeded, now_ms())], false)
            .await
            .unwrap_err();
        assert!(w.last_error().is_some());
        // The disk works again.
        let fixed = dir.path().join("fixed");
        std::fs::write(&fixed, b"").unwrap();
        std::fs::rename(&fixed, ledger_path(dir.path())).unwrap();
        for _ in 0..500 {
            if w.last_error().is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(w.last_error(), None);
        let l = load(dir.path(), KEEP).unwrap();
        let ids: Vec<&str> = l.records.iter().map(|r| r.job_id.as_str()).collect();
        assert_eq!(ids, ["a"]);
    }

    /// The file keeps what a job is now, not all it ever was, while the
    /// host runs; the records written after a compaction are in it too.
    #[tokio::test]
    async fn the_ledger_stays_small_while_the_host_runs() {
        let dir = tempfile::tempdir().unwrap();
        let w = Writer::start(dir.path(), 0, KEEP, Arc::new(|_, _| ())).unwrap();
        w.append(vec![rec("kept", HostJobState::Running, 0)], true)
            .await
            .unwrap();
        for _ in 0..200 {
            let mut old = rec("again", HostJobState::Failed, now_ms());
            old.stdout = vec![b'x'; 1024];
            w.append(vec![old], false).await.unwrap();
        }
        w.append(vec![rec("last", HostJobState::Running, 0)], true)
            .await
            .unwrap();
        let size = std::fs::metadata(ledger_path(dir.path())).unwrap().len();
        assert!(size < 2 * COMPACT_OVER, "{size} bytes");
        let l = load(dir.path(), KEEP).unwrap();
        let ids: Vec<&str> = l.records.iter().map(|r| r.job_id.as_str()).collect();
        assert_eq!((ids, l.last_seq), (vec!["kept", "again", "last"], 202));
    }
}
