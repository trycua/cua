// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Machine directory of the account mode: which account owns which
//! machine id, its display name, allowlist, sharing switch and the hash of
//! its machine token. Persisted as JSON (atomic replace) when a state file
//! is configured; in memory otherwise.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Mutex;

use base64::Engine as _;
use serde::{Deserialize, Serialize};

use crate::assertion::{now_secs, remove_stale_temps};
use crate::oidc::Identity;
use crate::persist::{Durable, MapUndo, StateFile};
use crate::share_web::{derived_label, is_machine_label};
use crate::storage::{store, Storage};

/// Prefix of machine tokens (tells them apart from static relay tokens and
/// account JWTs).
pub const MACHINE_TOKEN_PREFIX: &str = "cmt_";

/// The owner of a machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owner {
    /// Account id.
    pub id: String,
    /// Email, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// Display name, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// One registered machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineRecord {
    /// Machine id.
    pub id: String,
    /// The machine's name in share origins (`<s|p><key>-<share label>`),
    /// assigned at registration, never changed, and held by one machine at
    /// a time. Records from before this field existed get theirs when the
    /// directory is loaded ([`Records::load`]).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub share_label: String,
    /// Display name.
    pub name: String,
    /// Owner.
    pub owner: Owner,
    /// Account ids or emails the owner shares the machine with.
    #[serde(default)]
    pub allow: Vec<String>,
    /// Account ids or emails that may only watch: presence and the view-only
    /// stream, no input, no processes, no files. An entry here wins over the
    /// same account in `allow`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub viewers: Vec<String>,
    /// False after "stop sharing": no client reaches the machine.
    #[serde(default = "yes")]
    pub sharing: bool,
    /// Who stopped sharing (`machine` or `owner`) while `sharing` is off.
    /// The machine token may only undo a stop it made itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_by: Option<String>,
    /// SHA-256 (hex) of the current machine token.
    pub token_sha256: String,
    /// Registration time (Unix seconds).
    #[serde(default)]
    pub created_at: u64,
    /// For a Space a host provides: that host's machine id. Clients group
    /// such machines under their host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// Registered with proof the caller was an enrolled device or a fresh
    /// sign-in whose token proved MFA (S5), or confirmed since by an
    /// enrolled device (`POST /v1/machines/{id}/confirm`). A record
    /// registered with only an account token (no device session, no MFA
    /// claim) starts `false`: apps show it as "new" until confirmed, so a
    /// rogue machine a stolen session added stands out instead of blending
    /// in as one of the owner's own. Records from before this field existed
    /// default to confirmed (never retroactively flagged).
    #[serde(default = "yes")]
    pub confirmed: bool,
    /// What the registering client says about the machine (a Space in the
    /// owner's own cloud: its provider and place): no secrets, at most
    /// [`MAX_META`] keys `[a-z0-9._-]{1,64}` with values of at most 256
    /// characters. Shown to everyone who can see the machine.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub meta: BTreeMap<String, String>,
    /// Account ids of team members who left this team machine
    /// (`POST /v1/machines/{id}/leave`): the listing no longer shows it to
    /// them through the team. A direct share still shows it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hidden_for: Vec<String>,
}

fn yes() -> bool {
    true
}

/// How a caller relates to a machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The owning account.
    Owner,
    /// An allowlisted account.
    Shared,
    /// An account the owner shared the machine with to watch only.
    Viewer,
}

impl Role {
    /// `owner` / `shared`.
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Owner => "owner",
            Role::Shared => "shared",
            Role::Viewer => "viewer",
        }
    }
}

impl MachineRecord {
    /// The `allow` and `viewers` entries that name `who` (its account id,
    /// user id or email in any case), as written.
    pub fn entries_of(&self, who: &Identity) -> Vec<String> {
        let email = who.email.as_deref().unwrap_or("");
        self.allow
            .iter()
            .chain(&self.viewers)
            .filter(|a| {
                *a == &who.account
                    || *a == &who.user
                    || (!email.is_empty() && a.eq_ignore_ascii_case(email))
            })
            .cloned()
            .collect()
    }

    /// Whether `account` left this machine as a team member.
    pub fn hidden_from(&self, account: &str) -> bool {
        self.hidden_for.iter().any(|a| a == account)
    }

    /// The caller's role, if any.
    pub fn role_of(&self, who: &Identity) -> Option<Role> {
        if who.account == self.owner.id {
            return Some(Role::Owner);
        }
        let email = who.email.as_deref().unwrap_or("");
        let listed = |list: &[String]| {
            list.iter().any(|a| {
                a == &who.account
                    || a == &who.user
                    || (!email.is_empty() && a.eq_ignore_ascii_case(email))
            })
        };
        if listed(&self.viewers) {
            Some(Role::Viewer)
        } else if listed(&self.allow) {
            Some(Role::Shared)
        } else {
            None
        }
    }
}

/// Directory errors, mapped to HTTP statuses by the API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectoryError {
    /// 400.
    Invalid(String),
    /// 403.
    Forbidden(String),
    /// 404.
    NotFound,
    /// 409.
    Conflict(String),
    /// 500.
    Storage(String),
}

impl std::fmt::Display for DirectoryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(m) | Self::Forbidden(m) | Self::Conflict(m) | Self::Storage(m) => {
                f.write_str(m)
            }
            Self::NotFound => f.write_str("no such computer"),
        }
    }
}

/// Changes applied by `PATCH /v1/machines/{id}`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MachinePatch {
    /// New display name.
    #[serde(default)]
    pub name: Option<String>,
    /// Replacement allowlist.
    #[serde(default)]
    pub allow: Option<Vec<String>>,
    /// Replacement view-only list.
    #[serde(default)]
    pub viewers: Option<Vec<String>>,
    /// Sharing switch.
    #[serde(default)]
    pub sharing: Option<bool>,
    /// Meta keys to set, merged into [`MachineRecord::meta`]: an empty
    /// value removes the key. The merged result is checked with
    /// [`clean_meta`].
    #[serde(default)]
    pub meta: Option<BTreeMap<String, String>>,
}

/// A record as the directory file holds it.
#[derive(Serialize, Deserialize)]
struct Stored {
    #[serde(flatten)]
    record: MachineRecord,
    /// The account that owned the record's `host` when that computer was
    /// removed ([`Records::kept_from`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_owner: Option<String>,
}

/// The removed computer a Space was kept from.
#[derive(Debug)]
struct RemovedHost {
    id: String,
    owner: String,
}

/// The machine records with their unique index of share labels. Reads go
/// through the map; every write goes through the methods here, so a label
/// never names two machines.
#[derive(Debug, Default)]
struct Records {
    by_id: BTreeMap<String, MachineRecord>,
    /// Share label to machine id. A removed machine keeps its label until
    /// the removal is on disk, since a failed write brings the record back.
    labels: BTreeMap<String, String>,
    /// Space id to the removed computer it was kept from. The Space comes
    /// back when that computer registers again, so only the account that
    /// owned the computer may register its id meanwhile. It means something
    /// only while the Space still names that computer and it has no record.
    kept_from: BTreeMap<String, RemovedHost>,
}

impl std::ops::Deref for Records {
    type Target = BTreeMap<String, MachineRecord>;

    fn deref(&self) -> &Self::Target {
        &self.by_id
    }
}

impl Records {
    /// Indexes stored records and gives a share label to those without one.
    /// The outcome depends on the records alone, so it is the same at every
    /// start until the next change writes the labels to the file.
    ///
    /// 1. A stored label stays.
    /// 2. A machine without one gets the label its existing links carry
    ///    ([`derived_label`]). If several machines derive the same one, the
    ///    earliest registered gets it.
    /// 3. The remaining machines get an issued label.
    fn load(list: Vec<Stored>) -> Self {
        let mut records = Self::default();
        for Stored { record, host_owner } in list {
            if let (Some(id), Some(owner)) = (record.host.clone(), host_owner) {
                records
                    .kept_from
                    .insert(record.id.clone(), RemovedHost { id, owner });
            }
            records.by_id.insert(record.id.clone(), record);
        }
        let mut order: Vec<(u64, String)> = records
            .values()
            .map(|r| (r.created_at, r.id.clone()))
            .collect();
        order.sort();
        let mut unlabelled = Vec::new();
        for (_, id) in order {
            let stored = records.by_id[&id].share_label.clone();
            if is_machine_label(&stored) && records.label_free(&stored, &id) {
                records.labels.insert(stored, id);
            } else {
                unlabelled.push(id);
            }
        }
        unlabelled.retain(|id| match records.label_for(id) {
            Some(label) if derived_label(id).is_some() => {
                records.set_label(id, label);
                false
            }
            _ => true,
        });
        for id in unlabelled {
            if derived_label(&id).is_some() {
                tracing::warn!(machine = %id, "share label already in use; issued another");
            }
            let label = records.issue_label(&id);
            records.set_label(&id, label);
        }
        records
    }

    /// The account that owned the computer `space` was kept from.
    fn host_owner(&self, space: &MachineRecord) -> Option<&str> {
        self.kept_from
            .get(&space.id)
            .filter(|h| space.host.as_deref() == Some(h.id.as_str()))
            .map(|h| h.owner.as_str())
    }

    /// Notes whose computer `host` is on every Space that names it, before
    /// its record goes.
    fn keep_spaces_of(&mut self, host: &MachineRecord) {
        for space in self.by_id.values() {
            if space.host.as_deref() == Some(host.id.as_str()) {
                self.kept_from.insert(
                    space.id.clone(),
                    RemovedHost {
                        id: host.id.clone(),
                        owner: host.owner.id.clone(),
                    },
                );
            }
        }
    }

    /// Whether `id` was a computer of an account other than `account` whose
    /// Spaces were kept when it was removed.
    fn kept_for_another(&self, id: &str, account: &str) -> bool {
        self.by_id
            .values()
            .filter(|r| r.host.as_deref() == Some(id))
            .any(|r| self.host_owner(r).is_some_and(|owner| owner != account))
    }

    /// Whether machine `id` may hold `label`.
    fn label_free(&self, label: &str, id: &str) -> bool {
        self.labels.get(label).is_none_or(|holder| holder == id)
    }

    /// The label a new machine `id` gets: the one clients derive from its id
    /// when it has that form, else an issued one. `None` when another machine
    /// holds the derived label.
    fn label_for(&self, id: &str) -> Option<String> {
        match derived_label(id) {
            Some(label) => self.label_free(&label, id).then_some(label),
            None => Some(self.issue_label(id)),
        }
    }

    /// A label no other machine holds, computed from a hash of `id` so that
    /// the same machine gets the same one again.
    fn issue_label(&self, id: &str) -> String {
        (0u64..)
            .map(|n| {
                let input = format!("cua-share-label/v1\n{id}\n{n}");
                let digest = ring::digest::digest(&ring::digest::SHA256, input.as_bytes());
                hex::encode(&digest.as_ref()[..8])
            })
            .find(|label| self.label_free(label, id))
            .expect("a free share label")
    }

    fn set_label(&mut self, id: &str, label: String) {
        if let Some(r) = self.by_id.get_mut(id) {
            r.share_label = label.clone();
            self.labels.insert(label, id.to_owned());
        }
    }

    /// Makes `id` hold `record` (`None`: removed), returning what it held.
    fn put(&mut self, id: &str, record: Option<MachineRecord>) -> Option<MachineRecord> {
        match record {
            Some(r) => {
                self.labels.insert(r.share_label.clone(), id.to_owned());
                self.by_id.insert(id.to_owned(), r)
            }
            None => self.by_id.remove(id),
        }
    }

    /// Brings the index in line with machine `id` once a change to it is
    /// settled: frees `label` if the machine no longer uses it, and gives a
    /// record that came back another label if its own was taken meanwhile.
    fn reindex(&mut self, id: &str, label: &str) {
        let current = self.by_id.get(id).map(|r| r.share_label.clone());
        if current.as_deref() != Some(label)
            && self.labels.get(label).is_some_and(|holder| holder == id)
        {
            self.labels.remove(label);
        }
        if current.is_none() {
            self.kept_from.remove(id);
        }
        if let Some(current) = current {
            let label = if self.label_free(&current, id) {
                current
            } else {
                self.issue_label(id)
            };
            self.set_label(id, label);
        }
    }
}

/// The directory.
#[derive(Debug, Default)]
pub struct Directory {
    /// The directory file, written off the request path.
    pub(crate) file: StateFile,
    records: Mutex<Records>,
    max_per_account: usize,
    /// Where write failures are counted and reported.
    storage: std::sync::Arc<Storage>,
}

/// A change applied in memory whose write is queued.
struct Committed {
    id: String,
    /// The share label of the machine that changed.
    label: String,
    /// The change removed the machine.
    removed: bool,
    durable: Durable,
    undo: MapUndo<String, MachineRecord>,
}

/// A registration applied in memory whose write is queued: finish it with
/// [`Directory::finish_register`].
pub(crate) struct PendingRegistration {
    committed: Option<Committed>,
    record: MachineRecord,
    token: String,
}

/// The refusal of a new machine id that would share another machine's label.
pub(crate) fn share_label_conflict() -> DirectoryError {
    DirectoryError::Conflict(
        "computer id is too similar to one already in use; register with a new id".into(),
    )
}

pub(crate) fn hash_token(token: &str) -> String {
    hex::encode(ring::digest::digest(&ring::digest::SHA256, token.as_bytes()).as_ref())
}

fn new_token() -> String {
    use rand::RngCore as _;
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    format!(
        "{MACHINE_TOKEN_PREFIX}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    )
}

fn clean_name(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn clean_allow(allow: &[String]) -> Result<Vec<String>, DirectoryError> {
    if allow.len() > 64 {
        return Err(DirectoryError::Invalid(
            "at most 64 allowlist entries".into(),
        ));
    }
    let mut out: Vec<String> = Vec::new();
    for entry in allow {
        let e = entry.trim();
        if e.is_empty() || e.len() > 254 || e.chars().any(|c| c.is_control() || c == ' ') {
            return Err(DirectoryError::Invalid(format!(
                "invalid allowlist entry {entry:?}"
            )));
        }
        let e = if e.contains('@') {
            e.to_ascii_lowercase()
        } else {
            e.to_owned()
        };
        if !out.contains(&e) {
            out.push(e);
        }
    }
    Ok(out)
}

impl Directory {
    /// An in-memory directory.
    pub fn in_memory(max_per_account: usize) -> Self {
        Self {
            file: StateFile::in_memory(),
            records: Mutex::default(),
            max_per_account,
            storage: Default::default(),
        }
    }

    /// Loads (or starts) the directory persisted at `path`, first removing
    /// temp files an interrupted write left behind.
    pub fn open(path: PathBuf, max_per_account: usize) -> std::io::Result<Self> {
        Self::open_with(path, max_per_account, Default::default())
    }

    /// [`Directory::open`], reporting writes to `storage`.
    pub fn open_with(
        path: PathBuf,
        max_per_account: usize,
        storage: std::sync::Arc<Storage>,
    ) -> std::io::Result<Self> {
        remove_stale_temps(&path)?;
        let records = match std::fs::read(&path) {
            Ok(raw) => {
                let list: Vec<Stored> = serde_json::from_slice(&raw)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                Records::load(list)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Records::default(),
            Err(e) => return Err(e),
        };
        Ok(Self {
            file: StateFile::new(Some(path), store::DIRECTORY, storage.clone()),
            records: Mutex::new(records),
            max_per_account,
            storage,
        })
    }

    /// Whether the directory file is writable: no write failed lately
    /// without a successful one since (true for an in-memory directory).
    pub fn writes_ok(&self) -> bool {
        self.storage.store_ok(store::DIRECTORY)
    }

    /// Queues the directory file's new content: compact JSON, streamed by
    /// the writer thread to a temp file that replaces it. Never blocks on
    /// the disk (call it under the records lock).
    fn persist(&self, records: &Records) -> Durable {
        if !self.file.is_persisted() {
            return Durable::ready();
        }
        let snapshot: Vec<Stored> = records
            .values()
            .map(|r| Stored {
                record: r.clone(),
                host_owner: records.host_owner(r).map(str::to_owned),
            })
            .collect();
        self.file.replace(move |out| {
            serde_json::to_writer(&mut *out, &snapshot).map_err(std::io::Error::other)
        })
    }

    /// Makes `id` hold `record` (`None`: removed) in memory and queues the
    /// write; nothing when nothing changed. [`Self::settle`] (after the
    /// lock is released) waits for the write and undoes the change if it
    /// failed.
    fn commit(
        &self,
        records: &mut Records,
        id: &str,
        record: Option<MachineRecord>,
    ) -> Option<Committed> {
        if records.get(id) == record.as_ref() {
            return None;
        }
        let before = records.put(id, record.clone());
        Some(Committed {
            id: id.to_owned(),
            label: record
                .as_ref()
                .or(before.as_ref())
                .map(|r| r.share_label.clone())
                .unwrap_or_default(),
            removed: record.is_none(),
            durable: self.persist(records),
            undo: MapUndo::one(id.to_owned(), before, record),
        })
    }

    /// Waits (without holding the lock or blocking a worker) until the
    /// change is on disk. On a failed write the change is undone, unless
    /// another change replaced it since, and the caller gets the error.
    async fn settle(&self, committed: Option<Committed>) -> Result<(), DirectoryError> {
        let Some(c) = committed else { return Ok(()) };
        match c.durable.await {
            Ok(()) => {
                if c.removed {
                    let mut records = self.records.lock().expect("directory");
                    records.reindex(&c.id, &c.label);
                }
                Ok(())
            }
            Err(e) => {
                let mut records = self.records.lock().expect("directory");
                let undone = c.undo.undo(&mut records.by_id);
                records.reindex(&c.id, &c.label);
                // Re-queued only if a later write may carry the change.
                if undone && self.file.last_ok() {
                    self.persist(&records).detach();
                }
                Err(DirectoryError::Storage(e.to_string()))
            }
        }
    }

    /// Registers `id` for `who` (or rotates its token when `who` already
    /// owns it). `confirmed` sets [`MachineRecord::confirmed`] for a brand
    /// new record only; re-registering an existing one leaves it as it is.
    /// The same goes for [`MachineRecord::share_label`]; a new id whose
    /// derived label another machine holds is refused, because clients that
    /// derive the label would hand out links to that other machine.
    /// Returns the record and the new machine token.
    pub async fn register(
        &self,
        who: &Identity,
        id: &str,
        name: Option<&str>,
        allow: Option<&[String]>,
        confirmed: bool,
    ) -> Result<(MachineRecord, String), DirectoryError> {
        let pending = self.begin_register(who, id, name, allow, confirmed)?;
        self.finish_register(pending).await
    }

    /// The part of [`Self::register`] that decides and applies the change in
    /// memory. It never waits on the disk, so a caller can hold the relay's
    /// `machines` lock across it (`Relay::register_machine`).
    pub(crate) fn begin_register(
        &self,
        who: &Identity,
        id: &str,
        name: Option<&str>,
        allow: Option<&[String]>,
        confirmed: bool,
    ) -> Result<PendingRegistration, DirectoryError> {
        if !crate::valid_machine_id(id) {
            return Err(DirectoryError::Invalid("invalid computer id".into()));
        }
        let allow = allow.map(clean_allow).transpose()?;
        let token = new_token();
        let mut records = self.records.lock().expect("directory");
        let record = match records.get(id) {
            Some(existing) if existing.owner.id != who.account => {
                return Err(DirectoryError::Conflict(
                    "computer id registered to another account".into(),
                ))
            }
            Some(existing) => {
                let mut r = existing.clone();
                if let Some(name) = name.map(clean_name).filter(|n| !n.is_empty()) {
                    r.name = name;
                }
                if let Some(allow) = allow {
                    r.allow = allow;
                }
                r.owner.email = who.email.clone().or(r.owner.email);
                r.owner.name = who.name.clone().or(r.owner.name);
                r.token_sha256 = hash_token(&token);
                r
            }
            None => {
                let owned = records
                    .values()
                    .filter(|r| r.owner.id == who.account)
                    .count();
                if owned >= self.max_per_account {
                    return Err(DirectoryError::Forbidden(format!(
                        "an account may register at most {} computers",
                        self.max_per_account
                    )));
                }
                if records.kept_for_another(id, &who.account) {
                    return Err(DirectoryError::Conflict(
                        "computer id still holds the Spaces of another account; register with a new id".into(),
                    ));
                }
                let Some(share_label) = records.label_for(id) else {
                    return Err(share_label_conflict());
                };
                MachineRecord {
                    id: id.to_owned(),
                    share_label,
                    name: name
                        .map(clean_name)
                        .filter(|n| !n.is_empty())
                        .unwrap_or_else(|| id.chars().take(12).collect()),
                    owner: Owner {
                        id: who.account.clone(),
                        email: who.email.clone(),
                        name: who.name.clone(),
                    },
                    allow: allow.unwrap_or_default(),
                    viewers: Vec::new(),
                    sharing: true,
                    stopped_by: None,
                    token_sha256: hash_token(&token),
                    created_at: now_secs(),
                    host: None,
                    confirmed,
                    meta: BTreeMap::new(),
                    hidden_for: Vec::new(),
                }
            }
        };
        Ok(PendingRegistration {
            committed: self.commit(&mut records, id, Some(record.clone())),
            record,
            token,
        })
    }

    /// Waits until a registration is on disk (undone if the write failed).
    /// Returns the record and the new machine token.
    pub(crate) async fn finish_register(
        &self,
        pending: PendingRegistration,
    ) -> Result<(MachineRecord, String), DirectoryError> {
        self.settle(pending.committed).await?;
        Ok((pending.record, pending.token))
    }

    /// Marks `id` confirmed (an enrolled device vouched for a machine that
    /// registered without proof; S5).
    pub async fn confirm(&self, id: &str) -> Result<MachineRecord, DirectoryError> {
        let (committed, out) = {
            let mut records = self.records.lock().expect("directory");
            let mut changed = records.get(id).cloned().ok_or(DirectoryError::NotFound)?;
            let record = &mut changed;
            record.confirmed = true;
            let updated = record.clone();
            (self.commit(&mut records, id, Some(changed)), updated)
        };
        self.settle(committed).await?;
        Ok(out)
    }

    /// Replaces a machine's [`MachineRecord::meta`] (checked with
    /// [`clean_meta`]).
    pub async fn set_meta(
        &self,
        id: &str,
        meta: BTreeMap<String, String>,
    ) -> Result<MachineRecord, DirectoryError> {
        let meta = clean_meta(meta)?;
        let (committed, out) = {
            let mut records = self.records.lock().expect("directory");
            let mut changed = records.get(id).cloned().ok_or(DirectoryError::NotFound)?;
            let record = &mut changed;
            record.meta = meta;
            let record = record.clone();
            (self.commit(&mut records, id, Some(changed)), record)
        };
        self.settle(committed).await?;
        Ok(out)
    }

    /// Records the host a machine (a Space that host provides) belongs to.
    pub async fn set_host(
        &self,
        id: &str,
        host: Option<&str>,
    ) -> Result<MachineRecord, DirectoryError> {
        if let Some(h) = host {
            if !crate::valid_machine_id(h) {
                return Err(DirectoryError::Invalid("invalid host computer id".into()));
            }
        }
        let (committed, out) = {
            let mut records = self.records.lock().expect("directory");
            let mut changed = records.get(id).cloned().ok_or(DirectoryError::NotFound)?;
            let record = &mut changed;
            record.host = host.map(str::to_owned);
            let record = record.clone();
            (self.commit(&mut records, id, Some(changed)), record)
        };
        self.settle(committed).await?;
        Ok(out)
    }

    /// Holds the directory lock, as a slow write to disk would (tests).
    #[cfg(test)]
    pub(crate) fn hold_lock(&self) -> impl Sized + '_ {
        self.records.lock().expect("directory")
    }

    /// The machine a machine token belongs to.
    pub fn machine_for_token(&self, token: &str) -> Option<MachineRecord> {
        if !token.starts_with(MACHINE_TOKEN_PREFIX) {
            return None;
        }
        let hashed = hash_token(token);
        self.records
            .lock()
            .expect("directory")
            .values()
            .find(|r| {
                use subtle::ConstantTimeEq as _;
                bool::from(r.token_sha256.as_bytes().ct_eq(hashed.as_bytes()))
            })
            .cloned()
    }

    /// A record by id.
    pub fn get(&self, id: &str) -> Option<MachineRecord> {
        self.records.lock().expect("directory").get(id).cloned()
    }

    /// The id of the machine that holds share label `label`.
    pub fn id_for_share_label(&self, label: &str) -> Option<String> {
        let records = self.records.lock().expect("directory");
        let id = records.labels.get(label)?;
        records.contains_key(id).then(|| id.clone())
    }

    /// Inserts a record directly (tests).
    #[cfg(test)]
    pub(crate) fn insert_for_test(&self, mut record: MachineRecord) {
        let mut records = self.records.lock().expect("directory");
        let id = record.id.clone();
        record.share_label = records
            .label_for(&id)
            .unwrap_or_else(|| records.issue_label(&id));
        records.put(&id, Some(record));
    }

    /// The records of the distinct `ids`, without the detached ones
    /// ([`Self::is_detached`]), under a single directory lock.
    pub(crate) fn get_attached<'a>(
        &self,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> HashMap<String, MachineRecord> {
        let records = self.records.lock().expect("directory");
        let mut out = HashMap::new();
        for id in ids {
            if out.contains_key(id) {
                continue;
            }
            let attached = records
                .get(id)
                .filter(|r| r.host.as_ref().is_none_or(|h| records.contains_key(h)));
            if let Some(r) = attached {
                out.insert(id.to_owned(), r.clone());
            }
        }
        out
    }

    /// Every record.
    pub fn all(&self) -> Vec<MachineRecord> {
        self.records
            .lock()
            .expect("directory")
            .values()
            .cloned()
            .collect()
    }

    /// Whether `record` is a Space whose computer (its `host`) has no record:
    /// the computer was removed from the account but its Spaces were kept.
    /// A detached Space is not listed and cannot be reached; registering
    /// the computer again with the same id brings it back unchanged.
    pub fn is_detached(&self, record: &MachineRecord) -> bool {
        match record.host.as_deref() {
            Some(host) => !self.records.lock().expect("directory").contains_key(host),
            None => false,
        }
    }

    /// The records that name `host` as their computer.
    pub fn children_of(&self, host: &str) -> Vec<MachineRecord> {
        self.records
            .lock()
            .expect("directory")
            .values()
            .filter(|r| r.host.as_deref() == Some(host))
            .cloned()
            .collect()
    }

    /// Every record `who` owns or is allowlisted on, with the role.
    pub fn visible_to(&self, who: &Identity) -> Vec<(MachineRecord, Role)> {
        self.records
            .lock()
            .expect("directory")
            .values()
            .filter_map(|r| r.role_of(who).map(|role| (r.clone(), role)))
            .collect()
    }

    /// Applies `patch` to machine `id`.
    pub async fn update(
        &self,
        id: &str,
        patch: &MachinePatch,
    ) -> Result<MachineRecord, DirectoryError> {
        let allow = patch.allow.as_deref().map(clean_allow).transpose()?;
        let viewers = patch.viewers.as_deref().map(clean_allow).transpose()?;
        let (committed, out) = {
            let mut records = self.records.lock().expect("directory");
            let mut changed = records.get(id).cloned().ok_or(DirectoryError::NotFound)?;
            let record = &mut changed;
            if let Some(meta) = &patch.meta {
                let mut merged = record.meta.clone();
                for (k, v) in meta {
                    if v.is_empty() {
                        merged.remove(k);
                    } else {
                        merged.insert(k.clone(), v.clone());
                    }
                }
                record.meta = clean_meta(merged)?;
            }
            if let Some(name) = &patch.name {
                let name = clean_name(name);
                if name.is_empty() {
                    return Err(DirectoryError::Invalid("empty name".into()));
                }
                record.name = name;
            }
            if let Some(allow) = allow {
                record.allow = allow;
            }
            if let Some(viewers) = viewers {
                record.viewers = viewers;
            }
            if record.allow.len() + record.viewers.len() > 64 {
                return Err(DirectoryError::Invalid(
                    "at most 64 shared accounts per computer".into(),
                ));
            }
            if let Some(sharing) = patch.sharing {
                record.sharing = sharing;
                record.stopped_by = (!sharing).then(|| "owner".to_owned());
            }
            let updated = record.clone();
            (self.commit(&mut records, id, Some(changed)), updated)
        };
        self.settle(committed).await?;
        Ok(out)
    }

    /// Removes `people` (emails or account ids, any case) from the
    /// allowlist and the viewers of machine `id`. Returns the record when
    /// something was removed, `None` when nobody was listed (so a repeat
    /// changes nothing).
    pub async fn remove_shares(
        &self,
        id: &str,
        people: &[String],
    ) -> Result<Option<MachineRecord>, DirectoryError> {
        let (committed, out) = {
            let mut records = self.records.lock().expect("directory");
            let Some(mut changed) = records.get(id).cloned() else {
                return Ok(None);
            };
            let gone = |a: &String| people.iter().any(|p| p.eq_ignore_ascii_case(a));
            let before = changed.allow.len() + changed.viewers.len();
            changed.allow.retain(|a| !gone(a));
            changed.viewers.retain(|a| !gone(a));
            if changed.allow.len() + changed.viewers.len() == before {
                return Ok(None);
            }
            let updated = changed.clone();
            (self.commit(&mut records, id, Some(changed)), Some(updated))
        };
        self.settle(committed).await?;
        Ok(out)
    }

    /// Hides team machine `id` from `account`'s listing (it left it). A
    /// repeat changes nothing.
    pub async fn hide_for(&self, id: &str, account: &str) -> Result<MachineRecord, DirectoryError> {
        let (committed, out) = {
            let mut records = self.records.lock().expect("directory");
            let mut changed = records.get(id).cloned().ok_or(DirectoryError::NotFound)?;
            if !changed.hidden_from(account) {
                changed.hidden_for.push(account.to_owned());
            }
            let updated = changed.clone();
            (self.commit(&mut records, id, Some(changed)), updated)
        };
        self.settle(committed).await?;
        Ok(out)
    }

    /// Turns sharing on or off; `by` (`machine` or `owner`) is remembered
    /// while it is off.
    pub async fn set_sharing(
        &self,
        id: &str,
        sharing: bool,
        by: &str,
    ) -> Result<MachineRecord, DirectoryError> {
        let (committed, out) = {
            let mut records = self.records.lock().expect("directory");
            let mut changed = records.get(id).cloned().ok_or(DirectoryError::NotFound)?;
            let record = &mut changed;
            record.sharing = sharing;
            record.stopped_by = (!sharing).then(|| by.to_owned());
            let updated = record.clone();
            (self.commit(&mut records, id, Some(changed)), updated)
        };
        self.settle(committed).await?;
        Ok(out)
    }

    /// Removes machine `id` (revoking its token).
    pub async fn remove(&self, id: &str) -> Result<MachineRecord, DirectoryError> {
        let (committed, out) = {
            let mut records = self.records.lock().expect("directory");
            let removed = records.get(id).cloned().ok_or(DirectoryError::NotFound)?;
            records.keep_spaces_of(&removed);
            (self.commit(&mut records, id, None), removed)
        };
        self.settle(committed).await?;
        Ok(out)
    }

    /// Account deletion: forgets `account` where other accounts' records
    /// still name it, as someone who left a team machine
    /// ([`MachineRecord::hidden_for`]) and as the owner of a removed computer
    /// their Spaces were kept from. The file is rewritten every call, so a
    /// retry after a failed write finishes the job.
    pub async fn forget_account(&self, account: &str) -> Result<(), DirectoryError> {
        let durable = {
            let mut records = self.records.lock().expect("directory");
            for r in records.by_id.values_mut() {
                r.hidden_for.retain(|a| a != account);
            }
            records.kept_from.retain(|_, h| h.owner != account);
            self.persist(&records)
        };
        durable
            .await
            .map_err(|e| DirectoryError::Storage(e.to_string()))
    }
}

/// At most this many [`MachineRecord::meta`] keys.
pub const MAX_META: usize = 16;

/// Checks machine metadata: at most [`MAX_META`] keys of `[a-z0-9._-]`, 1
/// to 64 characters, and values of at most 256 characters with no control
/// characters.
pub fn clean_meta(
    meta: BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, DirectoryError> {
    if meta.len() > MAX_META {
        return Err(DirectoryError::Invalid(format!(
            "at most {MAX_META} meta keys"
        )));
    }
    for (k, v) in &meta {
        let key_ok = (1..=64).contains(&k.len())
            && k.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b));
        if !key_ok {
            return Err(DirectoryError::Invalid(format!("invalid meta key {k:?}")));
        }
        if v.chars().count() > 256 || v.chars().any(char::is_control) {
            return Err(DirectoryError::Invalid(format!(
                "invalid meta value for {k:?}"
            )));
        }
    }
    Ok(meta)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn who(account: &str, email: Option<&str>) -> Identity {
        Identity {
            user: account.into(),
            account: account.into(),
            email: email.map(str::to_owned),
            name: None,
            auth_time: None,
            issued_at: None,
            mfa: false,
            azp: None,
            orgs: Vec::new(),
        }
    }

    fn assert_no_account_ref(path: &std::path::Path, account: &str) {
        let content = std::fs::read_to_string(path).unwrap();
        let records: Vec<serde_json::Value> = serde_json::from_str(&content).unwrap();
        for r in &records {
            assert_ne!(
                r["owner"]["id"].as_str(),
                Some(account),
                "owner.id still references {account}"
            );
            for field in ["allow", "viewers", "hidden_for"] {
                if let Some(arr) = r[field].as_array() {
                    assert!(
                        !arr.iter().any(|v| v.as_str() == Some(account)),
                        "{field} still references {account}"
                    );
                }
            }
            assert_ne!(
                r.get("host_owner").and_then(|v| v.as_str()),
                Some(account),
                "host_owner still references {account}"
            );
        }
    }

    #[tokio::test]
    async fn a_removed_computers_id_waits_for_its_owner_while_its_spaces_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dir.json");
        let d = Directory::open(path.clone(), 32).unwrap();
        let (ada, bob) = (who("ada", None), who("bob", None));
        d.register(&ada, "computer-0001", None, None, true)
            .await
            .unwrap();
        d.register(&ada, "space-0001", None, None, true)
            .await
            .unwrap();
        d.set_host("space-0001", Some("computer-0001"))
            .await
            .unwrap();
        // Bob, an editor, has a Space on it too.
        d.register(&bob, "space-0002", None, None, true)
            .await
            .unwrap();
        d.set_host("space-0002", Some("computer-0001"))
            .await
            .unwrap();
        d.remove("computer-0001").await.unwrap();

        // Also after a restart.
        for d in [d, Directory::open(path.clone(), 32).unwrap()] {
            let taken = d.register(&bob, "computer-0001", None, None, true).await;
            assert!(
                matches!(&taken, Err(DirectoryError::Conflict(_))),
                "{taken:?}"
            );
            assert!(d.is_detached(&d.get("space-0001").unwrap()));
        }

        // Its owner brings it back, with every Space on it.
        let d = Directory::open(path.clone(), 32).unwrap();
        d.register(&ada, "computer-0001", None, None, true)
            .await
            .unwrap();
        assert!(!d.is_detached(&d.get("space-0001").unwrap()));
        assert!(!d.is_detached(&d.get("space-0002").unwrap()));

        // Nothing kept, or the owner's account deleted: the id is free.
        d.remove("computer-0001").await.unwrap();
        d.remove("space-0001").await.unwrap();
        assert!(d
            .register(&bob, "computer-0001", None, None, true)
            .await
            .is_err());
        d.forget_account("ada").await.unwrap();
        assert_no_account_ref(&path, "ada");
        d.register(&bob, "computer-0001", None, None, true)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn forget_account_with_all_hex_name_does_not_match_hashes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dir.json");
        let d = Directory::open(path.clone(), 32).unwrap();
        let (ada, bob) = (who("ada", None), who("bob", None));
        d.register(&ada, "comp-0001", None, None, true)
            .await
            .unwrap();
        d.register(&bob, "comp-0002", None, None, true)
            .await
            .unwrap();
        d.remove("comp-0001").await.unwrap();
        d.forget_account("ada").await.unwrap();
        assert_no_account_ref(&path, "ada");
    }

    #[tokio::test]
    async fn meta_is_checked_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dir.json");
        let d = Directory::open(path.clone(), 32).unwrap();
        let who = who("acct", None);
        d.register(&who, "cloud-00000000000000aa", Some("n"), None, true)
            .await
            .unwrap();
        let meta = BTreeMap::from([
            ("cua.cloud.provider".to_string(), "aws".to_string()),
            (
                "cua.cloud.place".to_string(),
                "AWS \u{b7} us-west-2".to_string(),
            ),
        ]);
        let r = d
            .set_meta("cloud-00000000000000aa", meta.clone())
            .await
            .unwrap();
        assert_eq!(r.meta, meta);
        let again = Directory::open(path, 32).unwrap();
        assert_eq!(again.get("cloud-00000000000000aa").unwrap().meta, meta);
        for bad in [
            BTreeMap::from([("Upper".to_string(), "x".to_string())]),
            BTreeMap::from([("k".to_string(), "x".repeat(257))]),
            BTreeMap::from([("k".to_string(), "a\nb".to_string())]),
            (0..17)
                .map(|i| (format!("k{i}"), "v".to_string()))
                .collect(),
        ] {
            assert!(matches!(clean_meta(bad), Err(DirectoryError::Invalid(_))));
        }
    }

    #[tokio::test]
    async fn a_patch_merges_meta_removes_empty_values_and_checks_the_result() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dir.json");
        let d = Directory::open(path.clone(), 32).unwrap();
        let who = who("acct", None);
        d.register(&who, "machine-0001", Some("n"), None, true)
            .await
            .unwrap();
        d.set_meta(
            "machine-0001",
            BTreeMap::from([("cua.host.os".to_string(), "macos".to_string())]),
        )
        .await
        .unwrap();
        let patch = |meta: &[(&str, &str)]| MachinePatch {
            meta: Some(
                meta.iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            ),
            ..Default::default()
        };
        // New keys join what is there.
        let r = d
            .update("machine-0001", &patch(&[("cua.res", "{\"v\":1}")]))
            .await
            .unwrap();
        assert_eq!(r.meta.len(), 2);
        assert_eq!(r.meta["cua.host.os"], "macos");
        assert_eq!(r.meta["cua.res"], "{\"v\":1}");
        // A later value replaces the earlier one; the other key stays.
        let r = d
            .update("machine-0001", &patch(&[("cua.res", "{\"v\":2}")]))
            .await
            .unwrap();
        assert_eq!(r.meta["cua.res"], "{\"v\":2}");
        assert_eq!(r.meta["cua.host.os"], "macos");
        // An empty value removes the key.
        let r = d
            .update("machine-0001", &patch(&[("cua.res", "")]))
            .await
            .unwrap();
        assert!(!r.meta.contains_key("cua.res"));
        assert_eq!(r.meta["cua.host.os"], "macos");
        // Bad meta changes nothing.
        assert!(matches!(
            d.update("machine-0001", &patch(&[("Bad Key", "x")])).await,
            Err(DirectoryError::Invalid(_))
        ));
        assert!(matches!(
            d.update("machine-0001", &patch(&[("cua.res", &"x".repeat(257))]))
                .await,
            Err(DirectoryError::Invalid(_))
        ));
        let again = Directory::open(path, 32).unwrap();
        assert_eq!(again.get("machine-0001").unwrap().meta, r.meta);
        // A patch without meta leaves it alone.
        let r = d
            .update("machine-0001", &MachinePatch::default())
            .await
            .unwrap();
        assert_eq!(r.meta, again.get("machine-0001").unwrap().meta);
    }

    #[tokio::test]
    async fn register_share_and_persist() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/machines.json");
        let d = Directory::open(path.clone(), 2).unwrap();
        let ada = who("ada", Some("ada@example.com"));
        let bob = who("bob", Some("Bob@Example.com"));
        let (rec, token) = d
            .register(&ada, "machine-0001", Some("Ada's Mac"), None, true)
            .await
            .unwrap();
        assert!(token.starts_with(MACHINE_TOKEN_PREFIX));
        assert_eq!(d.machine_for_token(&token).unwrap().id, rec.id);
        assert!(d.machine_for_token("cmt_nope").is_none());
        // Someone else cannot take the id; re-registering rotates the token.
        assert!(matches!(
            d.register(&bob, "machine-0001", None, None, true).await,
            Err(DirectoryError::Conflict(_))
        ));
        let (_, rotated) = d
            .register(&ada, "machine-0001", None, None, true)
            .await
            .unwrap();
        assert!(d.machine_for_token(&token).is_none());
        assert!(d.machine_for_token(&rotated).is_some());
        // Sharing by email (case-insensitive).
        assert_eq!(rec.role_of(&bob), None);
        d.update(
            "machine-0001",
            &MachinePatch {
                allow: Some(vec!["BOB@example.com".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let visible = d.visible_to(&bob);
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].1, Role::Shared);
        assert_eq!(d.visible_to(&ada)[0].1, Role::Owner);
        // A viewer entry wins over the same account in the allowlist.
        let rec = d
            .update(
                "machine-0001",
                &MachinePatch {
                    viewers: Some(vec!["bob@example.com".into()]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(rec.role_of(&bob), Some(Role::Viewer));
        assert_eq!(Role::Viewer.as_str(), "viewer");
        let rec = d
            .update(
                "machine-0001",
                &MachinePatch {
                    viewers: Some(vec![]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(rec.role_of(&bob), Some(Role::Shared));
        assert!(d
            .update(
                "machine-0001",
                &MachinePatch {
                    viewers: Some(vec!["not valid".into()]),
                    ..Default::default()
                },
            )
            .await
            .is_err());
        // Per-account limit.
        d.register(&ada, "machine-0002", None, None, true)
            .await
            .unwrap();
        assert!(matches!(
            d.register(&ada, "machine-0003", None, None, true).await,
            Err(DirectoryError::Forbidden(_))
        ));
        // Persisted and reloaded.
        let reopened = Directory::open(path, 2).unwrap();
        assert_eq!(
            reopened.get("machine-0001").unwrap().allow,
            ["bob@example.com"]
        );
        assert!(reopened.machine_for_token(&rotated).is_some());
        reopened.remove("machine-0001").await.unwrap();
        assert!(reopened.machine_for_token(&rotated).is_none());
        assert!(matches!(
            d.update("nope-0000", &MachinePatch::default()).await,
            Err(DirectoryError::NotFound)
        ));
    }

    #[tokio::test]
    async fn allowlist_is_validated() {
        let d = Directory::in_memory(4);
        let ada = who("ada", None);
        assert!(d
            .register(
                &ada,
                "machine-0001",
                None,
                Some(&["bad entry".into()]),
                true
            )
            .await
            .is_err());
        assert!(d.register(&ada, "BAD", None, None, true).await.is_err());
    }

    #[tokio::test]
    async fn confirmation_defaults_true_for_legacy_records_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machines.json");
        let d = Directory::open(path.clone(), 4).unwrap();
        let ada = who("ada", None);
        let (unproven, _) = d
            .register(&ada, "machine-0001", None, None, false)
            .await
            .unwrap();
        assert!(!unproven.confirmed);
        // Re-registering (a token rotation) leaves confirmation as it is.
        let (still_unproven, _) = d
            .register(&ada, "machine-0001", None, None, true)
            .await
            .unwrap();
        assert!(!still_unproven.confirmed);
        let confirmed = d.confirm("machine-0001").await.unwrap();
        assert!(confirmed.confirmed);
        assert!(matches!(
            d.confirm("nope-0000").await,
            Err(DirectoryError::NotFound)
        ));

        // A record written before this field existed deserializes as
        // confirmed (never retroactively flagged as new).
        let legacy = serde_json::json!([{
            "id": "machine-legacy",
            "name": "Old Mac",
            "owner": {"id": "ada"},
            "token_sha256": hash_token("t"),
        }]);
        std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let reopened = Directory::open(path, 4).unwrap();
        assert!(reopened.get("machine-legacy").unwrap().confirmed);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_write_leaves_the_directory_as_it_was() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir(&state).unwrap();
        let storage = std::sync::Arc::new(Storage::new(Some(state.clone()), Default::default()));
        let d = Directory::open_with(state.join("relay.json"), 4, storage.clone()).unwrap();
        let ada = who("ada", None);
        d.register(&ada, "machine-0001", Some("one"), None, true)
            .await
            .unwrap();
        let raw = std::fs::read_to_string(state.join("relay.json")).unwrap();
        assert!(!raw.contains('\n'), "compact JSON: {raw}");
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o500)).unwrap();
        let added = d
            .register(&ada, "machine-0002", Some("two"), None, true)
            .await;
        let renamed = d
            .update(
                "machine-0001",
                &MachinePatch {
                    name: Some("renamed".into()),
                    ..Default::default()
                },
            )
            .await;
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        if storage.failures(store::DIRECTORY) > 0 {
            assert!(matches!(added, Err(DirectoryError::Storage(_))));
            assert!(matches!(renamed, Err(DirectoryError::Storage(_))));
            assert!(
                d.get("machine-0002").is_none(),
                "not added in memory either"
            );
            assert_eq!(d.get("machine-0001").unwrap().name, "one");
            assert!(!d.writes_ok());
            assert_unique(&d);
        }
        // Writable again: the change goes through; an unchanged one writes
        // nothing.
        d.update(
            "machine-0001",
            &MachinePatch {
                name: Some("renamed".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(d.writes_ok());
        let writes = |s: &Storage| {
            s.metrics()
                .lines()
                .find(|l| l.starts_with("cua_relay_state_writes_total{store=\"directory\"}"))
                .unwrap()
                .to_owned()
        };
        let before = writes(&storage);
        d.set_host("machine-0001", None).await.unwrap();
        assert_eq!(writes(&storage), before);
    }

    /// Two ids with the same first 16 characters.
    const P: &str = "0123456789abcdef";

    fn id(suffix: &str) -> String {
        format!("{P}{suffix}")
    }

    fn assert_unique(d: &Directory) {
        let records = d.records.lock().unwrap();
        assert_eq!(records.labels.len(), records.len());
        for r in records.values() {
            assert!(is_machine_label(&r.share_label), "{r:?}");
            assert_eq!(records.labels.get(&r.share_label), Some(&r.id));
        }
    }

    fn stored(id: &str, created_at: u64, label: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id, "name": id, "owner": {"id": format!("owner-{id}")},
            "token_sha256": id, "created_at": created_at, "share_label": label,
        })
    }

    #[tokio::test]
    async fn a_share_label_belongs_to_its_first_machine() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dir.json");
        let d = Directory::open(path.clone(), 8).unwrap();
        let (ada, bob) = (who("ada", None), who("bob", None));
        let first = id("0000000000000000");
        let (rec, _) = d.register(&ada, &first, None, None, true).await.unwrap();
        assert_eq!(rec.share_label, P, "the label existing clients derive");
        for (who, other) in [(&bob, id("extra")), (&bob, id("")), (&ada, id("1"))] {
            assert!(matches!(
                d.register(who, &other, None, None, true).await,
                Err(DirectoryError::Conflict(_))
            ));
            assert!(d.get(&other).is_none());
            assert_eq!(d.id_for_share_label(P).as_ref(), Some(&first));
        }
        // Only the exact label resolves.
        for other in [&P[..12], &P[..15], first.as_str(), ""] {
            assert_eq!(d.id_for_share_label(other), None, "{other}");
        }
        // Registering again keeps the label; so does a restart.
        let (again, _) = d.register(&ada, &first, None, None, true).await.unwrap();
        assert_eq!(again.share_label, P);
        assert_unique(&d);
        let d = Directory::open(path, 8).unwrap();
        assert_eq!(d.id_for_share_label(P).as_ref(), Some(&first));
        assert!(d.register(&bob, &id("x"), None, None, true).await.is_err());
        // Once the machine is removed, its label is free.
        d.remove(&first).await.unwrap();
        assert_eq!(d.id_for_share_label(P), None);
        let (rec, _) = d.register(&bob, &id("x"), None, None, true).await.unwrap();
        assert_eq!(rec.share_label, P);
        assert_unique(&d);
    }

    #[tokio::test]
    async fn ids_that_derive_no_label_get_an_issued_one() {
        let d = Directory::in_memory(8);
        let ada = who("ada", None);
        // Both start with the same 16 characters.
        let (a, _) = d
            .register(&ada, "cloud-00000000000000aa", None, None, true)
            .await
            .unwrap();
        let (b, _) = d
            .register(&ada, "cloud-00000000000000bb", None, None, true)
            .await
            .unwrap();
        assert_ne!(a.share_label, b.share_label);
        assert_eq!(a.share_label.len(), 16);
        assert_unique(&d);
        // The same machine gets the same label again.
        d.remove(&a.id).await.unwrap();
        let (again, _) = d.register(&ada, &a.id, None, None, true).await.unwrap();
        assert_eq!(again.share_label, a.share_label);
        // An issued label is skipped when a machine already holds it.
        let d = Directory::in_memory(8);
        d.register(&ada, &format!("{}ffff", a.share_label), None, None, true)
            .await
            .unwrap();
        let (moved, _) = d.register(&ada, &a.id, None, None, true).await.unwrap();
        assert_ne!(moved.share_label, a.share_label);
        assert_unique(&d);
    }

    #[test]
    fn concurrent_registrations_never_share_a_label() {
        let d = Directory::in_memory(64);
        let start = std::sync::Barrier::new(16);
        let registered = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for n in 0..16 {
                let (d, start, registered) = (&d, &start, &registered);
                s.spawn(move || {
                    let account = who(&format!("account-{n}"), None);
                    start.wait();
                    if d.begin_register(&account, &id(&format!("{n:04}")), None, None, true)
                        .is_ok()
                    {
                        registered.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                });
            }
        });
        assert_eq!(registered.into_inner(), 1);
        assert_eq!(d.all().len(), 1);
        assert_unique(&d);
    }

    #[tokio::test]
    async fn stored_records_without_labels_are_migrated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dir.json");
        let (early, late) = (id("ffff"), id("0000"));
        let alone = "fedcba9876543210fedcba9876543210";
        let list = vec![
            stored(&late, 20, ""),
            stored(&early, 10, ""),
            stored(alone, 30, ""),
            stored("0123456789abcd", 5, ""),
            stored("machine-0001", 1, ""),
        ];
        std::fs::write(&path, serde_json::to_vec(&list).unwrap()).unwrap();
        let labels = |d: &Directory| -> BTreeMap<String, String> {
            d.all().into_iter().map(|r| (r.id, r.share_label)).collect()
        };
        let d = Directory::open(path.clone(), 8).unwrap();
        assert_unique(&d);
        // Links that name one machine keep working; of two machines with the
        // same prefix, the one registered first keeps it.
        assert_eq!(d.id_for_share_label(&alone[..16]).as_deref(), Some(alone));
        assert_eq!(
            d.id_for_share_label("0123456789abcd").as_deref(),
            Some("0123456789abcd")
        );
        assert_eq!(d.id_for_share_label(P).as_ref(), Some(&early));
        assert_ne!(d.get(&late).unwrap().share_label, P);
        // The same outcome at every start, and it is written with the next
        // change: removing the first machine does not relabel the other.
        let first = labels(&d);
        let d = Directory::open(path.clone(), 8).unwrap();
        assert_eq!(labels(&d), first);
        d.remove(&early).await.unwrap();
        let d = Directory::open(path, 8).unwrap();
        assert_eq!(d.get(&late).unwrap().share_label, first[&late]);
        assert_eq!(d.id_for_share_label(P), None);
        assert_unique(&d);
    }

    #[test]
    fn stored_labels_are_kept_unique() {
        let list = |v: Vec<serde_json::Value>| -> Vec<Stored> {
            serde_json::from_value(v.into()).unwrap()
        };
        let d = Directory {
            records: Mutex::new(Records::load(list(vec![
                // Holds the label the next one would derive.
                stored("machine-0001", 9, P),
                stored(&id("0000"), 1, ""),
                // The same label twice, and one that is no label.
                stored("machine-0002", 2, "aaaaaaaaaaaaaaaa"),
                stored("machine-0003", 3, "aaaaaaaaaaaaaaaa"),
                stored("machine-0004", 4, "Not.A.Label"),
            ]))),
            ..Directory::in_memory(8)
        };
        assert_unique(&d);
        assert_eq!(d.id_for_share_label(P).as_deref(), Some("machine-0001"));
        assert_eq!(
            d.id_for_share_label("aaaaaaaaaaaaaaaa").as_deref(),
            Some("machine-0002")
        );
    }

    #[tokio::test]
    async fn a_removed_machine_keeps_its_label_until_the_removal_is_written() {
        use futures_util::FutureExt as _;
        let dir = tempfile::tempdir().unwrap();
        let d = Directory::open(dir.path().join("dir.json"), 8).unwrap();
        let (ada, bob) = (who("ada", None), who("bob", None));
        let first = id("0000");
        d.register(&ada, &first, None, None, true).await.unwrap();
        let stall = d.file.stall();
        let mut removal = Box::pin(d.remove(&first));
        assert!(removal.as_mut().now_or_never().is_none());
        assert_eq!(d.id_for_share_label(P), None);
        assert!(matches!(
            d.begin_register(&bob, &id("x"), None, None, true),
            Err(DirectoryError::Conflict(_))
        ));
        drop(stall);
        removal.await.unwrap();
        d.register(&bob, &id("x"), None, None, true).await.unwrap();
        assert_unique(&d);
    }

    #[test]
    fn a_record_that_comes_back_never_takes_a_label_in_use() {
        let mut records = Records::load(
            serde_json::from_value(serde_json::json!([stored(&id("0000"), 1, P)])).unwrap(),
        );
        let first = records.put(&id("0000"), None).unwrap();
        records.reindex(&first.id, P);
        assert!(records.labels.is_empty());
        let mut second = first.clone();
        second.id = id("x");
        records.put(&second.id, Some(second.clone()));
        records.by_id.insert(first.id.clone(), first.clone());
        records.reindex(&first.id, P);
        assert_eq!(records.labels.get(P), Some(&second.id));
        let moved = &records[&first.id].share_label;
        assert_ne!(moved, P);
        assert_eq!(records.labels.get(moved), Some(&first.id));
    }
}
