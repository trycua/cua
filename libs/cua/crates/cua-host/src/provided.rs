//! Spaces this host provides to the owner's other devices (`cua host setup
//! --provide-spaces`), and how a client picks the host by name.
//!
//! The host's cua daemon creates each Space with its own runtimes (Lume for
//! macOS VMs, Docker for Linux containers) when an enrolled device of the
//! owner asks through the relay, attaches it to the relay as its own
//! machine, and keeps:
//!
//! - `<cua home>/host/provided-spaces.json` (0600): the Spaces it provides,
//!   with each one's relay machine token (so it can remove the machine when
//!   the Space is deleted);
//! - `<cua home>/host/spaces-audit.jsonl` (0600): every remote create,
//!   delete and refusal, and every settings change, one hash-chained JSON
//!   line each, so an edited or truncated log is reported as such.
//!
//! [`match_machine`] resolves the name a person or an agent gave ("spare
//! mac mini") to one of the account's relay machines, or returns the
//! choices when more than one fits.

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::relay::Machine;
use crate::{Error, Result};

/// Apple's macOS license allows at most two additional macOS instances (VMs)
/// per Mac. Apple Virtualization, which Lume runs on, refuses a third one.
pub const MACOS_VM_LICENSE_LIMIT: u32 = 2;

/// Provided Spaces at once unless the owner sets another limit.
pub const DEFAULT_MAX_SPACES: u32 = 4;

/// Why macOS VMs are limited, for people.
pub const MACOS_LIMIT_REASON: &str = "Apple's macOS license allows two macOS VMs per Mac (Apple Virtualization, which Lume runs on, enforces it)";

/// The host's two independent settings and its limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostSpacesSettings {
    /// This machine's own desktop is a Space (screen, input, shell, files).
    pub share_desktop: bool,
    /// Accept Space create, list and delete requests from the owner's
    /// enrolled devices and the accounts the machine is shared with.
    pub provide_spaces: bool,
    /// At most this many provided Spaces at once (0: no limit).
    pub max_spaces: u32,
    /// At most this many macOS VMs on this Mac (never above
    /// [`MACOS_VM_LICENSE_LIMIT`]).
    pub max_macos_vms: u32,
    /// The provided Spaces may use at most this much memory in total, in GB
    /// (0: no limit).
    pub max_memory_gb: u32,
    /// The provided Spaces may use at most this much disk in total, in GB
    /// (0: no limit).
    pub max_disk_gb: u32,
    /// A provided Space may run at most this many minutes (0: no limit).
    pub max_run_minutes: u32,
}

impl Default for HostSpacesSettings {
    fn default() -> Self {
        Self {
            share_desktop: true,
            provide_spaces: false,
            max_spaces: DEFAULT_MAX_SPACES,
            max_macos_vms: MACOS_VM_LICENSE_LIMIT,
            max_memory_gb: 0,
            max_disk_gb: 0,
            max_run_minutes: 0,
        }
    }
}

/// What a machine set up for access is for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostProfile {
    /// Your own desktop, reached from your other devices (the default):
    /// share the desktop, and provide Spaces as the machine already does
    /// (a new relay setup provides them; see
    /// [`crate::default_provide_spaces`]).
    #[default]
    Desktop,
    /// A spare machine that runs Spaces for you: do not share its desktop,
    /// provide Spaces.
    Spare,
}

impl HostProfile {
    /// Parses `desktop` / `spare`.
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "desktop" | "" => Ok(Self::Desktop),
            "spare" | "spaces" => Ok(Self::Spare),
            other => Err(Error::InvalidArgument(format!(
                "profile {other:?}: use desktop (share this desktop) or spare (only provide Spaces)"
            ))),
        }
    }

    /// `(share_desktop, provide_spaces)` of the profile. `None` leaves
    /// providing Spaces to [`crate::default_provide_spaces`]: on for a new
    /// relay setup, kept as it is on a machine already set up.
    pub fn settings(self) -> (bool, Option<bool>) {
        match self {
            Self::Desktop => (true, None),
            Self::Spare => (false, Some(true)),
        }
    }
}

/// A Space this host provides.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvidedSpace {
    /// The relay machine it is reached as (`relay:<machine>`).
    pub relay_machine: String,
    /// The Space on this host (`local:<name>`).
    pub local_space: String,
    /// Display name.
    pub name: String,
    /// The image, as requested.
    pub image: String,
    /// `linux`, `macos`, `windows` (empty when unknown).
    #[serde(default)]
    pub os: String,
    /// `container` or `vm` (empty when unknown).
    #[serde(default)]
    pub kind: String,
    /// `lume`, `runc`, ... (empty when unknown).
    #[serde(default)]
    pub runtime: String,
    /// Who created it, for people.
    pub created_by: String,
    /// The account id that created it (the relay-asserted `acct`, or
    /// `local`).
    pub created_by_account: String,
    /// Unix milliseconds.
    pub created_at_ms: u64,
    /// The relay machine token (removes the machine on delete). Never
    /// serialized to status or clients.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub machine_token: String,
    /// The relay the machine is on.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub relay_url: String,
    /// A Space provided without the relay (a host in direct mode): the
    /// port on the host's direct address forwarded to its cua-spacesd. 0
    /// for a Space on the relay (`relay_machine` is then set).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub direct_port: u16,
    /// vCPUs the Space was admitted with (0: not recorded, counted as the
    /// default Space).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub cpus: u32,
    /// Memory (MiB) the Space was admitted with (0: not recorded).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub memory_mb: u64,
    /// Disk (GiB) the Space was admitted with (0: not recorded).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub disk_gb: u32,
    /// Reached through this host's own channel (its forward listens on
    /// loopback), not on the host's direct address.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub routed: bool,
    /// The creator's role on this host then: `owner` or `shared` (empty: a
    /// record from before it was kept).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub created_by_role: String,
    /// The key of the create that made it: the same account asking again
    /// with it gets this Space, not a second one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub create_key: String,
    /// The network tree it is in (empty: its own).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tree: String,
    /// Which sandbox of its name it is, with `sandbox_created_at`: the
    /// ownership id of the create that made the sandbox (`None`: it has none,
    /// as a fork).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_create_id: Option<String>,
    /// When its sandbox was created, as the sandbox's own state says (empty:
    /// a record from before it was kept). A sandbox of the same name with
    /// another identity is not this Space.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sandbox_created_at: String,
}

impl std::fmt::Debug for ProvidedSpace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProvidedSpace")
            .field("relay_machine", &self.relay_machine)
            .field("local_space", &self.local_space)
            .field("name", &self.name)
            .field("image", &self.image)
            .field("os", &self.os)
            .field("kind", &self.kind)
            .field("runtime", &self.runtime)
            .field("created_by", &self.created_by)
            .field("created_by_account", &self.created_by_account)
            .field("created_at_ms", &self.created_at_ms)
            .field("machine_token", &"<redacted>")
            .field("relay_url", &self.relay_url)
            .field("direct_port", &self.direct_port)
            .field("cpus", &self.cpus)
            .field("memory_mb", &self.memory_mb)
            .field("disk_gb", &self.disk_gb)
            .field("routed", &self.routed)
            .field("created_by_role", &self.created_by_role)
            .field("create_key", &self.create_key)
            .field("tree", &self.tree)
            .field("sandbox_create_id", &self.sandbox_create_id)
            .field("sandbox_created_at", &self.sandbox_created_at)
            .finish()
    }
}

/// What a Space is counted at when its record does not say: the default
/// Space (4 GiB of memory, 16 GiB of disk).
pub const DEFAULT_SPACE_MEMORY_MB: u64 = 4096;
/// See [`DEFAULT_SPACE_MEMORY_MB`].
pub const DEFAULT_SPACE_DISK_GB: u64 = 16;

/// Memory (MiB) a create asking for `asked` (0: the default) is counted at.
pub fn admitted_memory_mb(asked: u64) -> u64 {
    if asked == 0 {
        DEFAULT_SPACE_MEMORY_MB
    } else {
        asked
    }
}

/// Disk (GiB) a create asking for `asked` (0: the default) is counted at.
pub fn admitted_disk_gb(asked: u32) -> u64 {
    if asked == 0 {
        DEFAULT_SPACE_DISK_GB
    } else {
        u64::from(asked)
    }
}

/// The memory (MiB) the Spaces were admitted with.
pub fn used_memory_mb(spaces: &[ProvidedSpace]) -> u64 {
    spaces.iter().map(|s| admitted_memory_mb(s.memory_mb)).sum()
}

/// The disk (GiB) the Spaces were admitted with.
pub fn used_disk_gb(spaces: &[ProvidedSpace]) -> u64 {
    spaces.iter().map(|s| admitted_disk_gb(s.disk_gb)).sum()
}

/// MiB as whole GB, rounded up (what a limit shown in GB counts).
pub fn gb_up(mb: u64) -> u32 {
    mb.div_ceil(1024).min(u64::from(u32::MAX)) as u32
}

fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

fn is_zero(n: &u16) -> bool {
    *n == 0
}

impl ProvidedSpace {
    /// Whether this is a macOS VM (counts against the license limit).
    pub fn is_macos(&self) -> bool {
        self.os == "macos" || is_macos_image(&self.image)
    }

    /// Whether it is provided without the relay (reached at the host's
    /// direct address on [`ProvidedSpace::direct_port`]).
    pub fn is_direct(&self) -> bool {
        self.direct_port != 0
    }

    /// The id people and the audit know it by: `relay:<machine>`, or its
    /// `local:<name>` on the host for a direct Space.
    pub fn label(&self) -> String {
        if self.relay_machine.is_empty() {
            self.local_space.clone()
        } else {
            format!("relay:{}", self.relay_machine)
        }
    }

    /// The record without its secrets (for status and clients).
    pub fn public(&self) -> Self {
        Self {
            machine_token: String::new(),
            ..self.clone()
        }
    }
}

/// Whether `image` names a macOS guest: the `macos` alias (`macos`,
/// `macos:26`) or a reference whose repository is a macOS image.
pub fn is_macos_image(image: &str) -> bool {
    let i = image.trim().to_ascii_lowercase();
    let i = i.strip_prefix("lume:").unwrap_or(&i);
    if i == "macos" || i.starts_with("macos:") || i.starts_with("macos-") {
        return true;
    }
    // `ghcr.io/trycua/macos:26`, `ghcr.io/trycua/macos-sequoia-cua:latest`.
    let repo = i.split(['@', ':']).next().unwrap_or("");
    let last = i
        .rsplit('/')
        .next()
        .unwrap_or("")
        .split(['@', ':'])
        .next()
        .unwrap_or("");
    i.contains('/') && (last == "macos" || last.starts_with("macos-") || repo.ends_with("/macos"))
}

/// `<host dir>/provided-spaces.json`.
pub fn provided_path(host_dir: &Path) -> PathBuf {
    host_dir.join("provided-spaces.json")
}

/// `<host dir>/spaces-audit.jsonl`.
pub fn audit_path(host_dir: &Path) -> PathBuf {
    host_dir.join("spaces-audit.jsonl")
}

/// The Spaces this host provides (with their secrets), oldest first.
pub fn load_provided(host_dir: &Path) -> Result<Vec<ProvidedSpace>> {
    match std::fs::read(provided_path(host_dir)) {
        Ok(b) => serde_json::from_slice(&b)
            .map_err(|e| Error::Internal(format!("{}: {e}", provided_path(host_dir).display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e.into()),
    }
}

/// Replaces the provided Spaces (0600).
pub fn save_provided(host_dir: &Path, all: &[ProvidedSpace]) -> Result<()> {
    let text =
        serde_json::to_string_pretty(all).map_err(|e| Error::Internal(e.to_string()))? + "\n";
    crate::host::write_secret(&provided_path(host_dir), &text)
}

/// Reads, changes with `f` and saves the provided Spaces as one step:
/// creates and deletes running at once (a batch of forks a host makes for
/// another machine) never lose each other's records. Serialized in this
/// process, which is the only writer (the host's daemon).
pub fn update_provided<R>(
    host_dir: &Path,
    f: impl FnOnce(&mut Vec<ProvidedSpace>) -> R,
) -> Result<R> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut all = load_provided(host_dir)?;
    let r = f(&mut all);
    save_provided(host_dir, &all)?;
    Ok(r)
}

// ------------------------------------------------------------------ audit

/// The hashed part of an audit line (field order is the canonical form).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct AuditBody {
    seq: u64,
    ts_ms: u64,
    action: String,
    who: String,
    space: String,
    detail: String,
    prev: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct AuditLine {
    #[serde(flatten)]
    body: AuditBody,
    hash: String,
}

const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";
/// Lines read of one file at most: more than a build that never moved a full
/// log aside could write (200,001).
const MAX_AUDIT_LINES: usize = 250_000;
/// A log with this many lines is moved to `<path>.1` (replacing the one
/// before) and the chain goes on in a new file, so the work and the disk an
/// entry takes stay bounded and a flood of them never stops the audit.
const ROTATE_AUDIT_LINES: usize = 20_000;
/// Characters kept of a detail, and of each other field.
const MAX_AUDIT_DETAIL: usize = 500;
const MAX_AUDIT_FIELD: usize = 200;

fn audit_hash(body: &AuditBody) -> String {
    let json = serde_json::to_string(body).expect("serializable");
    let mut h = Sha256::new();
    h.update(body.prev.as_bytes());
    h.update(b"\n");
    h.update(json.as_bytes());
    hex::encode(h.finalize())
}

/// One line of the host's Spaces audit, for display.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpacesAuditRecord {
    /// Unix milliseconds.
    pub at_ms: u64,
    /// `create`, `delete`, `refused` or `config`.
    pub action: String,
    /// Who: an account, or `local`.
    pub who: String,
    /// The relay machine or Space.
    pub space: String,
    /// Detail.
    pub detail: String,
}

/// The audit's newest entries and whether its chain verified.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpacesAuditReport {
    /// Newest first.
    pub recent: Vec<SpacesAuditRecord>,
    /// Set when the chain does not verify.
    pub error: Option<String>,
}

fn rotated_audit_path(host_dir: &Path) -> PathBuf {
    host_dir.join("spaces-audit.jsonl.1")
}

/// The verified lines of one audit file and what is wrong after them. The
/// first follows `prev`; `None`: whatever it names (what came before it was
/// moved aside).
fn read_chain(
    path: &Path,
    mut prev: Option<String>,
) -> std::result::Result<(Vec<AuditLine>, Option<String>), Error> {
    let f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((vec![], None)),
        Err(e) => return Err(e.into()),
    };
    let mut out = Vec::new();
    for (i, line) in BufReader::new(f).lines().enumerate() {
        if i >= MAX_AUDIT_LINES {
            return Ok((out, Some("audit log too long to verify".into())));
        }
        let Ok(line) = line else {
            return Ok((out, Some(format!("line {}: unreadable", i + 1))));
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(e) = serde_json::from_str::<AuditLine>(&line) else {
            return Ok((out, Some(format!("line {}: malformed", i + 1))));
        };
        if prev.as_ref().is_some_and(|prev| e.body.prev != *prev) {
            return Ok((out, Some(format!("line {}: chain broken", i + 1))));
        }
        if audit_hash(&e.body) != e.hash {
            return Ok((out, Some(format!("line {}: altered", i + 1))));
        }
        prev = Some(e.hash.clone());
        out.push(e);
    }
    Ok((out, None))
}

/// The verified lines of the log moved aside, what is wrong in it, and the
/// hash the current log goes on from (the genesis when none was moved aside).
#[allow(clippy::type_complexity)]
fn read_rotated(
    host_dir: &Path,
) -> std::result::Result<(Vec<AuditLine>, Option<String>, String), Error> {
    let (lines, error) = read_chain(&rotated_audit_path(host_dir), None)?;
    let tail = lines
        .last()
        .map_or_else(|| GENESIS.to_string(), |l| l.hash.clone());
    Ok((lines, error, tail))
}

/// Appends one event to the host's Spaces audit (hash-chained after the
/// last verified line; a log that no longer verifies is refused rather
/// than extended, so tampering stays visible).
///
/// One writer at a time, in every process (the daemon and the CLI both
/// write): two that chained after the same line broke the chain, and with it
/// every later entry.
pub fn audit(host_dir: &Path, action: &str, who: &str, space: &str, detail: &str) -> Result<()> {
    std::fs::create_dir_all(host_dir)?;
    let path = audit_path(host_dir);
    let lock = cua_home::open_private(
        &host_dir.join("spaces-audit.lock"),
        // Windows File::lock rejects an append-only handle. Never truncate the
        // shared lock file; the audit log itself remains append-only.
        std::fs::File::options()
            .create(true)
            .read(true)
            .append(true),
    )?;
    // Released when `lock` is closed, also if this process dies.
    lock.lock()?;
    let (older, older_error, tail) = read_rotated(host_dir)?;
    let (lines, error) = read_chain(&path, Some(tail))?;
    if let Some(e) = older_error.or(error) {
        return Err(Error::Internal(format!(
            "{}: {e}; not appending to an altered audit log",
            path.display()
        )));
    }
    if lines.len() >= ROTATE_AUDIT_LINES {
        std::fs::rename(&path, rotated_audit_path(host_dir))?;
    }
    let (seq, prev) = lines
        .last()
        .or(older.last())
        .map(|l| (l.body.seq + 1, l.hash.clone()))
        .unwrap_or((0, GENESIS.to_string()));
    let field = |s: &str| s.chars().take(MAX_AUDIT_FIELD).collect::<String>();
    let body = AuditBody {
        seq,
        ts_ms: crate::host::now_ms(),
        action: field(action),
        who: field(who),
        space: field(space),
        detail: detail.chars().take(MAX_AUDIT_DETAIL).collect(),
        prev,
    };
    let hash = audit_hash(&body);
    let line = serde_json::to_string(&AuditLine { body, hash })
        .map_err(|e| Error::Internal(e.to_string()))?
        + "\n";
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut f = opts.open(&path)?;
    let before = f.metadata()?.len();
    if let Err(e) = f.write_all(line.as_bytes()) {
        // Half a line (a full disk) would break the chain for good.
        let _ = f.set_len(before);
        return Err(e.into());
    }
    f.sync_all()?;
    Ok(())
}

/// The newest `limit` audit events, newest first, and whether the chain
/// verified.
pub fn read_audit(host_dir: &Path, limit: usize) -> SpacesAuditReport {
    // Not while an entry is written or the log is moved aside.
    let lock = std::fs::File::open(host_dir.join("spaces-audit.lock"));
    if let Ok(lock) = &lock {
        let _ = lock.lock_shared();
    }
    let read = read_rotated(host_dir).and_then(|(older, older_error, tail)| {
        let (lines, error) = read_chain(&audit_path(host_dir), Some(tail))?;
        Ok((older, lines, older_error.or(error)))
    });
    match read {
        Ok((older, lines, error)) => SpacesAuditReport {
            recent: older
                .into_iter()
                .chain(lines)
                .rev()
                .take(limit)
                .map(|l| SpacesAuditRecord {
                    at_ms: l.body.ts_ms,
                    action: l.body.action,
                    who: l.body.who,
                    space: l.body.space,
                    detail: l.body.detail,
                })
                .collect(),
            error,
        },
        Err(e) => SpacesAuditReport {
            recent: vec![],
            error: Some(e.to_string()),
        },
    }
}

// --------------------------------------------------------------- matching

/// How a machine name resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MachineMatch {
    /// Exactly one machine fits best.
    One(Box<Machine>),
    /// Several fit equally well: ask which.
    Ambiguous(Vec<Machine>),
    /// None fits.
    None,
}

/// Words that say nothing about which machine is meant.
const FILLER: &[&str] = &[
    "my", "the", "a", "an", "on", "of", "our", "s", "machine", "computer", "host", "box",
];

fn tokens(s: &str) -> Vec<String> {
    s.to_ascii_lowercase()
        .replace('\'', "")
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect()
}

fn significant(s: &str) -> Vec<String> {
    tokens(s)
        .into_iter()
        .filter(|t| !FILLER.contains(&t.as_str()))
        .collect()
}

/// How many query words `m` (its name or id) contains: a word counts when
/// it equals a word of the name, starts one (at least three letters), or
/// appears in the name with its separators removed ("macmini").
fn score(query: &[String], m: &Machine) -> usize {
    let mut words = tokens(&m.name);
    words.extend(tokens(&m.id));
    let squashed: String = format!("{}{}", m.name, m.id)
        .to_ascii_lowercase()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    query
        .iter()
        .filter(|q| {
            words
                .iter()
                .any(|w| w == *q || (q.len() >= 3 && w.starts_with(q.as_str())))
                || (q.len() >= 3 && squashed.contains(q.as_str()))
        })
        .count()
}

/// Resolves `query` (a machine id, its exact name, or words from its name
/// such as "spare mac mini") among `machines`:
///
/// 1. an exact id or name (case-insensitive) wins;
/// 2. otherwise the machines containing the most query words, as long as
///    they contain at least half of them: one is [`MachineMatch::One`],
///    several are [`MachineMatch::Ambiguous`] (the caller asks which).
///
/// So "spare mac mini" picks "Mac mini (spare)" over "dillons-mac-mini",
/// and picks "dillons-mac-mini" when it is the only Mac mini.
pub fn match_machine(query: &str, machines: &[Machine]) -> MachineMatch {
    let q = query.trim();
    let q = q
        .strip_prefix("host:")
        .or_else(|| q.strip_prefix("relay:"))
        .unwrap_or(q)
        .trim();
    if q.is_empty() {
        return MachineMatch::None;
    }
    let exact: Vec<&Machine> = machines
        .iter()
        .filter(|m| m.id == q || m.name.eq_ignore_ascii_case(q))
        .collect();
    match exact.as_slice() {
        [one] => return MachineMatch::One(Box::new((*one).clone())),
        [] => {}
        many => return MachineMatch::Ambiguous(many.iter().map(|m| (*m).clone()).collect()),
    }
    let words = significant(q);
    if words.is_empty() {
        return MachineMatch::None;
    }
    let scored: Vec<(usize, &Machine)> = machines.iter().map(|m| (score(&words, m), m)).collect();
    let best = scored.iter().map(|(s, _)| *s).max().unwrap_or(0);
    if best == 0 || best * 2 < words.len() {
        return MachineMatch::None;
    }
    let top: Vec<Machine> = scored
        .into_iter()
        .filter(|(s, _)| *s == best)
        .map(|(_, m)| m.clone())
        .collect();
    match top.len() {
        1 => MachineMatch::One(Box::new(top.into_iter().next().expect("one"))),
        _ => MachineMatch::Ambiguous(top),
    }
}

/// A person-readable list of machines (`"Mac mini (spare)" (0123abcd...)`).
pub fn describe_choices(machines: &[Machine]) -> String {
    machines
        .iter()
        .map(|m| {
            format!(
                "{:?} (host:{}{})",
                if m.name.is_empty() { &m.id } else { &m.name },
                m.id,
                if m.online { "" } else { ", offline" }
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {

    /// Writes `n` entries to the log at once; the hash of the last.
    fn many_entries(host_dir: &Path, n: usize) -> String {
        let mut prev = GENESIS.to_string();
        let mut text = String::new();
        for seq in 0..n as u64 {
            let body = AuditBody {
                seq,
                ts_ms: seq,
                action: "refused".into(),
                who: "a".into(),
                space: "s".into(),
                detail: String::new(),
                prev,
            };
            let hash = audit_hash(&body);
            prev = hash.clone();
            text += &serde_json::to_string(&AuditLine { body, hash }).unwrap();
            text.push('\n');
        }
        std::fs::write(audit_path(host_dir), text).unwrap();
        prev
    }

    /// However many entries there are, the next one is written and the chain
    /// holds across the file that was moved aside.
    #[test]
    fn a_flood_of_entries_never_stops_the_audit() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        // What a build that kept one file ended with.
        many_entries(d, 200_001);
        audit(d, "create", "ada", "relay:x", "first").unwrap();
        audit(d, "delete", "ada", "relay:x", "second").unwrap();
        let r = read_audit(d, 3);
        assert_eq!(r.error, None);
        let actions: Vec<&str> = r.recent.iter().map(|e| e.action.as_str()).collect();
        assert_eq!(actions, ["delete", "create", "refused"]);
        let now = std::fs::read_to_string(audit_path(d)).unwrap();
        assert_eq!(now.lines().count(), 2, "an entry reads a bounded log");
    }

    /// A change in the file that was moved aside, or its loss, shows.
    #[test]
    fn a_log_moved_aside_is_still_checked() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        many_entries(d, ROTATE_AUDIT_LINES);
        audit(d, "create", "ada", "relay:x", "").unwrap();
        let aside = rotated_audit_path(d);
        let text = std::fs::read_to_string(&aside).unwrap();
        std::fs::write(&aside, text.replacen("refused", "allowed", 1)).unwrap();
        assert!(read_audit(d, 1).error.unwrap().contains("altered"));
        assert!(audit(d, "create", "ada", "relay:x", "").is_err());
        std::fs::remove_file(&aside).unwrap();
        assert!(read_audit(d, 1).error.unwrap().contains("chain broken"));
    }

    #[test]
    fn an_audit_entry_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let long = "x".repeat(100_000);
        audit(dir.path(), &long, &long, &long, &long).unwrap();
        let len = std::fs::metadata(audit_path(dir.path())).unwrap().len();
        assert!(len < 2_000, "{len} bytes");
        assert_eq!(read_audit(dir.path(), 1).error, None);
    }

    /// Records added from many threads at once are all kept.
    #[test]
    fn concurrent_updates_keep_every_record() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_path_buf();
        let threads: Vec<_> = (0..16)
            .map(|i| {
                let d = d.clone();
                std::thread::spawn(move || {
                    update_provided(&d, |all| {
                        all.push(ProvidedSpace {
                            local_space: format!("local:s{i}"),
                            ..Default::default()
                        })
                    })
                    .unwrap()
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(load_provided(&d).unwrap().len(), 16);
    }

    use super::*;

    fn m(id: &str, name: &str) -> Machine {
        Machine {
            id: id.into(),
            name: name.into(),
            online: true,
            ..Default::default()
        }
    }

    fn one(q: &str, ms: &[Machine]) -> String {
        match match_machine(q, ms) {
            MachineMatch::One(m) => m.id.clone(),
            other => panic!("{q}: {other:?}"),
        }
    }

    #[test]
    fn spare_mac_mini_resolves_by_words() {
        let spare = m("aaaa1111", "Mac mini (spare)");
        let dillons = m("bbbb2222", "dillons-mac-mini");
        let studio = m("cccc3333", "Studio");
        let all = [spare.clone(), dillons.clone(), studio.clone()];
        assert_eq!(one("spare mac mini", &all), "aaaa1111");
        assert_eq!(one("my spare Mac mini", &all), "aaaa1111");
        // The only Mac mini matches without "spare" in its name.
        assert_eq!(
            one("spare mac mini", &[dillons.clone(), studio.clone()]),
            "bbbb2222"
        );
        assert_eq!(
            one("macmini", &[dillons.clone(), studio.clone()]),
            "bbbb2222"
        );
        // Exact id and name win, with or without the `host:` prefix.
        assert_eq!(one("host:cccc3333", &all), "cccc3333");
        assert_eq!(one("studio", &all), "cccc3333");
        assert_eq!(one("dillons-mac-mini", &all), "bbbb2222");
    }

    #[test]
    fn ties_are_ambiguous_and_strangers_are_none() {
        let a = m("aaaa1111", "Mac mini (office)");
        let b = m("bbbb2222", "Mac mini (spare)");
        match match_machine("mac mini", &[a.clone(), b.clone()]) {
            MachineMatch::Ambiguous(c) => {
                assert_eq!(c.len(), 2);
                let text = describe_choices(&c);
                assert!(text.contains("host:aaaa1111") && text.contains("host:bbbb2222"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            match_machine("windows laptop", std::slice::from_ref(&a)),
            MachineMatch::None
        );
        assert_eq!(
            match_machine("the machine", std::slice::from_ref(&a)),
            MachineMatch::None
        );
        assert_eq!(match_machine("", &[a]), MachineMatch::None);
    }

    #[test]
    fn macos_images_are_recognized() {
        for i in [
            "macos",
            "macos:26",
            "MACOS:15",
            "lume:macos",
            "ghcr.io/trycua/macos:26",
            "ghcr.io/trycua/macos-sequoia-cua:latest",
        ] {
            assert!(is_macos_image(i), "{i}");
        }
        for i in [
            "linux",
            "ghcr.io/trycua/linux:24.04",
            "ubuntu:24.04",
            "",
            "notmacos",
        ] {
            assert!(!is_macos_image(i), "{i}");
        }
    }

    #[test]
    fn profiles() {
        assert_eq!(
            HostProfile::parse("spare").unwrap().settings(),
            (false, Some(true))
        );
        // The desktop profile leaves providing Spaces to the default (on
        // for a new setup, unchanged on a machine already set up).
        assert_eq!(
            HostProfile::parse("desktop").unwrap().settings(),
            (true, None)
        );
        assert!(HostProfile::parse("laptop").is_err());
    }

    #[test]
    fn audit_chains_and_detects_edits() {
        let dir = tempfile::tempdir().unwrap();
        audit(dir.path(), "create", "ada", "space-1", "linux").unwrap();
        audit(dir.path(), "delete", "ada", "space-1", "").unwrap();
        let r = read_audit(dir.path(), 10);
        assert_eq!(r.error, None);
        assert_eq!(
            r.recent
                .iter()
                .map(|e| e.action.as_str())
                .collect::<Vec<_>>(),
            ["delete", "create"]
        );
        let p = audit_path(dir.path());
        let text = std::fs::read_to_string(&p)
            .unwrap()
            .replace("\"ada\"", "\"eve\"");
        std::fs::write(&p, text).unwrap();
        assert!(
            read_audit(dir.path(), 10)
                .error
                .unwrap()
                .contains("altered")
        );
        assert!(audit(dir.path(), "create", "x", "y", "").is_err());
    }

    /// Creates and deletes running at once each get their line, and the chain
    /// still verifies.
    #[test]
    fn concurrent_audits_keep_one_chain() {
        let dir = tempfile::tempdir().unwrap();
        std::thread::scope(|s| {
            for t in 0..8 {
                let dir = dir.path();
                s.spawn(move || {
                    for i in 0..10 {
                        audit(dir, "create", "ada", &format!("space-{t}-{i}"), "").unwrap();
                    }
                });
            }
        });
        let r = read_audit(dir.path(), 1000);
        assert_eq!(r.error, None);
        assert_eq!(r.recent.len(), 80);
    }

    #[test]
    fn provided_spaces_round_trip_without_leaking_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let s = ProvidedSpace {
            relay_machine: "space-1".into(),
            machine_token: "cmt_secret".into(),
            image: "macos:26".into(),
            ..Default::default()
        };
        save_provided(dir.path(), std::slice::from_ref(&s)).unwrap();
        assert_eq!(load_provided(dir.path()).unwrap(), vec![s.clone()]);
        assert!(s.is_macos());
        assert!(
            !serde_json::to_string(&s.public())
                .unwrap()
                .contains("cmt_secret")
        );
    }
}
