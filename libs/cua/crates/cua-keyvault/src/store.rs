// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The on-disk vault.
//!
//! ```text
//! <dir>/                 0700
//!   vault.json           header: format, vault id, protector records (wrapped VMK only)
//!   meta.sealed          Meta, AEAD under HKDF(VMK, "meta"), AAD = vault id
//!   items/<id>.sealed    {rev, wrapped item key, payload}; AAD = vault | id | rev
//!   blobs/<sha256>.sealed  a big file's bytes, content-addressed; AAD = vault | hash
//!   audit.log            hash-chained JSONL (see `audit`)
//! ```
//!
//! Every file is written 0600 through a temporary file, `fsync` and rename.
//! The `meta.sealed` rename is made durable before the anti-rollback counter
//! (see [`crate::rollback`]) advances: a counter that outlived the index it
//! counts would make an honest vault look rolled back after a power cut.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::audit::{AuditEntry, AuditEvent, AuditLog, Verification};
use crate::crypto::{self, Sealed, SecretKey};
use crate::model::{ItemMeta, ItemPayload, Meta};
use crate::protector::{Protector, ProtectorRecord};
use crate::{Error, Result};

/// Header format version this build reads and writes.
///
/// Format 2 stores one sealed item per secret (cookie, localStorage value,
/// password or file) grouped by app. Format 1 held whole-app sessions; it
/// was only ever shipped in previews and is not migrated (see
/// [`Error::OldFormat`]).
pub const FORMAT: u32 = 2;
/// Largest item payload accepted (bundles above this are refused).
pub const MAX_ITEM_BYTES: usize = 256 * 1024 * 1024;

/// Largest sealed file read back: [`MAX_ITEM_BYTES`] in base64, plus the
/// envelope around it.
const MAX_SEALED_BYTES: u64 = MAX_ITEM_BYTES as u64 / 3 * 4 + 1024 * 1024;
/// Largest unsealed file read back (`vault.json`, the rollback counter).
pub(crate) const MAX_PLAIN_FILE_BYTES: u64 = 1024 * 1024;

/// `vault.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Header {
    /// Format version.
    pub format: u32,
    /// Vault id.
    pub vault_id: String,
    /// Created, Unix ms.
    pub created_ms: u64,
    /// Protectors.
    pub protectors: Vec<ProtectorRecord>,
}

/// What [`Vault::upsert_items`] did with one item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpsertOutcome {
    /// A new item.
    Created,
    /// An existing item whose value changed.
    Updated,
    /// An existing item saved again with the same value (only its
    /// timestamp moved).
    Unchanged,
}

/// One saved item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Upsert {
    /// The item id (existing items keep theirs).
    pub id: String,
    /// What happened.
    pub outcome: UpsertOutcome,
}

#[derive(Serialize, Deserialize)]
struct ItemRecord {
    id: String,
    rev: u64,
    wrapped_key: Sealed,
    payload: Sealed,
}

struct Keys {
    vmk: SecretKey,
    meta: SecretKey,
    wrap: SecretKey,
    audit: SecretKey,
    blob: SecretKey,
}

impl Keys {
    fn from_vmk(vmk: SecretKey) -> Self {
        Self {
            meta: vmk.derive(b"cua-keyvault/v1/meta"),
            wrap: vmk.derive(b"cua-keyvault/v1/item-wrap"),
            audit: vmk.derive(b"cua-keyvault/v1/audit"),
            blob: vmk.derive(b"cua-keyvault/v2/blob"),
            vmk,
        }
    }
}

// The delivery and its intended log entries become durable together. The
// extra field is absent outside an unfinished delivery. Older readers ignore it.
#[derive(Serialize, Deserialize)]
struct StoredMeta<M, P> {
    #[serde(flatten)]
    meta: M,
    #[serde(default)]
    pending_delivery: P,
}

struct MetaCommit {
    generation: u64,
    plan: Option<Vec<AuditEntry>>,
}

/// A vault on disk; locked until [`Vault::unlock`].
pub struct Vault {
    dir: PathBuf,
    header: Header,
    audit: AuditLog,
    // A locked suffix cannot be anchored by opening the vault. Resume its
    // interrupted delivery only when the caller would seal that suffix.
    deferred_delivery: Vec<AuditEntry>,
    recovery_blocked: bool,
    keys: Option<Keys>,
    meta: Option<Meta>,
    /// Monotonic generation anchor kept outside the sealed files, to detect a
    /// whole-vault rollback (red-team F5). `None` disables the check.
    anchor: Option<Box<dyn crate::rollback::GenerationAnchor>>,
}

impl std::fmt::Debug for Vault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vault")
            .field("dir", &self.dir)
            .field("vault_id", &self.header.vault_id)
            .field("unlocked", &self.keys.is_some())
            .finish_non_exhaustive()
    }
}

/// Writes `bytes` to `path` with mode 0600, atomically (tmp, fsync, rename).
/// An error means `path` was not replaced. The rename itself may still be
/// lost to a power cut until [`sync_replaced`] succeeds.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| Error::Invalid(format!("{} has no parent", path.display())))?;
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("f"),
        crypto::random_id()?
    ));
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        if let Err(e) = f.write_all(bytes).and_then(|()| f.sync_all()) {
            drop(f);
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        #[cfg(test)]
        io_trace::push("flush", path);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    #[cfg(test)]
    io_trace::push("rename", path);
    Ok(())
}

/// Reads a file of the vault. The directory is not trusted, so a link or
/// anything else that is not a file, and a file over `max` bytes, is refused.
pub(crate) fn read_private(path: &Path, max: u64) -> std::io::Result<Vec<u8>> {
    let refuse = |why: &str| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{} {why}", path.display()),
        )
    };
    let f = cua_home::open_no_follow(path, std::fs::OpenOptions::new().read(true))?;
    let meta = f.metadata()?;
    if !meta.is_file() {
        return Err(refuse("is not a regular file"));
    }
    let mut out = Vec::with_capacity(meta.len().min(max) as usize);
    f.take(max + 1).read_to_end(&mut out)?;
    if out.len() as u64 > max {
        return Err(refuse("is too large"));
    }
    Ok(out)
}

/// Overwrites a sealed file, then unlinks it (best effort on copy-on-write
/// file systems; destroying the wrapped key is what makes this a shred). A
/// link is unlinked and what it points at is left alone.
fn shred(path: &Path) -> std::io::Result<()> {
    let zero = || -> std::io::Result<()> {
        let mut f = cua_home::open_no_follow(path, std::fs::OpenOptions::new().write(true))?;
        let meta = f.metadata()?;
        if meta.is_file() {
            std::io::copy(&mut std::io::repeat(0).take(meta.len()), &mut f)?;
            f.sync_data()?;
        }
        Ok(())
    };
    let _ = zero();
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// The directory holding `path` (`.` for a bare file name).
fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// Makes the rename that last replaced `path` survive power loss.
pub(crate) fn sync_replaced(path: &Path) -> Result<()> {
    #[cfg(test)]
    io_trace::sync(path)?;
    #[cfg(unix)]
    sync_dir(parent_dir(path))?;
    // Windows has no directory sync. A file's name is part of its own
    // metadata there, so flushing the renamed file commits the rename, and
    // with it every rename the filesystem journaled earlier.
    #[cfg(not(unix))]
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .sync_all()?;
    Ok(())
}

/// Creates `dir` (and parents), 0700 from the start, and forces a `dir`
/// already there to 0700.
pub fn private_dir(dir: &Path) -> Result<()> {
    cua_home::create_private_dirs(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Syncs a directory so recent entry additions or renames survive power loss.
fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn meta_aad(vault_id: &str) -> Vec<u8> {
    format!("cua-keyvault/v1/meta|{vault_id}").into_bytes()
}

fn item_aad(vault_id: &str, id: &str, rev: u64, part: &str) -> Vec<u8> {
    format!("cua-keyvault/v1/item-{part}|{vault_id}|{id}|{rev}").into_bytes()
}

fn blob_aad(vault_id: &str, hash: &str) -> Vec<u8> {
    format!("cua-keyvault/v2/blob|{vault_id}|{hash}").into_bytes()
}

/// Whether `name` is a [`write_private`] temporary file.
fn is_temporary(name: &str) -> bool {
    name.starts_with('.') && name.ends_with(".tmp")
}

fn valid_hash(h: &str) -> bool {
    h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

impl Vault {
    /// Whether a vault exists in `dir`.
    pub fn exists(dir: &Path) -> bool {
        dir.join("vault.json").is_file()
    }

    /// Creates a vault with the given protectors (at least one) and returns
    /// it unlocked.
    pub fn create(dir: &Path, protectors: &[&dyn Protector]) -> Result<Vault> {
        Self::create_inner(dir, protectors, None)
    }

    /// [`Self::create`] with `anchor` attached (see [`Self::with_anchor`]).
    /// The anchor is recorded before the vault exists: one that cannot be
    /// written leaves nothing, not a vault whose recovery key nobody saw.
    pub fn create_anchored(
        dir: &Path,
        protectors: &[&dyn Protector],
        anchor: Box<dyn crate::rollback::GenerationAnchor>,
    ) -> Result<Vault> {
        Self::create_inner(dir, protectors, Some(anchor))
    }

    fn create_inner(
        dir: &Path,
        protectors: &[&dyn Protector],
        anchor: Option<Box<dyn crate::rollback::GenerationAnchor>>,
    ) -> Result<Vault> {
        if protectors.is_empty() {
            return Err(Error::Invalid(
                "a vault needs at least one protector".into(),
            ));
        }
        if Self::exists(dir) {
            return Err(Error::Invalid(format!(
                "a vault already exists in {}",
                dir.display()
            )));
        }
        private_dir(dir)?;
        private_dir(&dir.join("items"))?;
        let vault_id = crypto::random_id()?;
        let vmk = SecretKey::generate()?;
        let mut records = Vec::new();
        for p in protectors {
            records.push(p.enroll(&vault_id, &vmk)?);
        }
        let header = Header {
            format: FORMAT,
            vault_id,
            created_ms: crate::now_ms(),
            protectors: records,
        };
        let audit = AuditLog::open(dir.join("audit.log"))?;
        let mut v = Vault {
            dir: dir.to_path_buf(),
            header,
            audit,
            deferred_delivery: Vec::new(),
            recovery_blocked: false,
            keys: Some(Keys::from_vmk(vmk)),
            meta: Some(Meta::default()),
            anchor: None,
        };
        v.save_meta()?;
        if let Some(anchor) = anchor {
            v = v.with_anchor(anchor)?;
        }
        // `vault.json` is what makes a vault exist, so it comes last: a crash
        // before it leaves nothing, not a vault that can never be opened.
        v.commit_header(v.header.clone())?;
        Ok(v)
    }

    /// Writes `vault.json` durably, and adopts `header` once it is in place.
    /// A removed protector must not come back after a power cut, nor a new
    /// recovery key be lost.
    fn commit_header(&mut self, header: Header) -> Result<()> {
        let path = self.dir.join("vault.json");
        write_private(&path, &serde_json::to_vec_pretty(&header)?)?;
        self.header = header;
        sync_replaced(&path)
    }

    /// Opens a vault, locked.
    pub fn open(dir: &Path) -> Result<Vault> {
        let raw = read_private(&dir.join("vault.json"), MAX_PLAIN_FILE_BYTES).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Error::NoVault(format!("no Keyvault at {}", dir.display()))
            } else {
                e.into()
            }
        })?;
        let header: Header =
            serde_json::from_slice(&raw).map_err(|e| Error::Corrupt(format!("vault.json: {e}")))?;
        if header.format < FORMAT {
            return Err(Error::OldFormat(header.format));
        }
        if header.format != FORMAT {
            return Err(Error::Corrupt(format!(
                "vault format {} is not supported by this build (expects {FORMAT})",
                header.format
            )));
        }
        let audit = AuditLog::open(dir.join("audit.log"))?;
        Ok(Vault {
            dir: dir.to_path_buf(),
            header,
            audit,
            deferred_delivery: Vec::new(),
            recovery_blocked: false,
            keys: None,
            meta: None,
            anchor: None,
        })
    }

    /// Attaches a monotonic generation anchor kept outside the sealed files, so
    /// a whole-vault rollback is refused at unlock (red-team F5). Attach it
    /// before unlocking. When the vault is already unlocked (just created), the
    /// current generation is recorded immediately.
    pub fn with_anchor(
        mut self,
        anchor: Box<dyn crate::rollback::GenerationAnchor>,
    ) -> Result<Self> {
        if let Some(meta) = &self.meta {
            sync_replaced(&self.meta_path())?;
            anchor.record(&self.header.vault_id, meta.generation)?;
        }
        self.anchor = Some(anchor);
        Ok(self)
    }

    /// The header.
    pub fn header(&self) -> &Header {
        &self.header
    }

    /// The vault directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether the vault is unlocked.
    pub fn is_unlocked(&self) -> bool {
        self.keys.is_some()
    }

    /// Unlocks with `protector`, trying every record of its kind.
    pub fn unlock(&mut self, protector: &dyn Protector) -> Result<()> {
        let mut last = Error::WrongCredential;
        for rec in self
            .header
            .protectors
            .iter()
            .filter(|r| r.kind == protector.kind())
        {
            match protector.unwrap(&self.header.vault_id, rec) {
                Ok(vmk) => {
                    let keys = Keys::from_vmk(vmk);
                    let StoredMeta {
                        meta,
                        pending_delivery,
                    } = self.load_current_meta(&keys)?;
                    // The process that wrote this index may have died before
                    // syncing it.
                    self.commit_generation(meta.generation)?;
                    self.keys = Some(keys);
                    self.meta = Some(meta);
                    if let Err(error) = self
                        .note_audit_loss()
                        .and_then(|()| self.settle_staged_records())
                    {
                        self.lock();
                        return Err(error);
                    }
                    self.shred_unindexed_records();
                    if !pending_delivery.is_empty()
                        && let Err(error) = self.resume_delivery(pending_delivery)
                    {
                        self.lock();
                        return Err(error);
                    }
                    return Ok(());
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    /// Checks that `protector` opens this vault, locked or unlocked, without
    /// changing anything: a locked vault stays locked, an unlocked one keeps
    /// its keys.
    ///
    /// Unwrapping a record is not enough. `vault.json` is not authenticated,
    /// so the record could have been planted around some other key. The key it
    /// yields must be the one in use or, when locked, open the metadata.
    pub fn verify(&self, protector: &dyn Protector) -> Result<()> {
        let mut last = Error::WrongCredential;
        for rec in self
            .header
            .protectors
            .iter()
            .filter(|r| r.kind == protector.kind())
        {
            match protector.unwrap(&self.header.vault_id, rec) {
                Ok(vmk) => {
                    return match &self.keys {
                        Some(keys) if crypto::ct_eq(vmk.expose(), keys.vmk.expose()) => Ok(()),
                        Some(_) => Err(Error::Corrupt(
                            "a protector does not hold this vault's key".into(),
                        )),
                        None => self.load_current_meta(&Keys::from_vmk(vmk)).map(|_| ()),
                    };
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    /// Forgets every key (they are zeroized on drop).
    pub fn lock(&mut self) {
        self.deferred_delivery.clear();
        self.recovery_blocked = false;
        self.keys = None;
        self.meta = None;
    }

    fn keys(&self) -> Result<&Keys> {
        self.keys.as_ref().ok_or(Error::Locked)
    }

    fn meta_path(&self) -> PathBuf {
        self.dir.join("meta.sealed")
    }

    fn load_meta(&self, keys: &Keys) -> Result<StoredMeta<Meta, Vec<AuditEntry>>> {
        let raw = read_private(&self.meta_path(), MAX_SEALED_BYTES)?;
        let sealed: Sealed = serde_json::from_slice(&raw)
            .map_err(|e| Error::Corrupt(format!("meta.sealed: {e}")))?;
        let plain = crypto::open(&keys.meta, &meta_aad(&self.header.vault_id), &sealed)
            .map_err(|_| Error::Corrupt("meta.sealed does not authenticate".into()))?;
        serde_json::from_slice(&plain).map_err(|e| Error::Corrupt(format!("meta: {e}")))
    }

    /// [`Self::load_meta`], refusing state older than the external monotonic
    /// anchor (red-team F5). Fails closed.
    fn load_current_meta(&self, keys: &Keys) -> Result<StoredMeta<Meta, Vec<AuditEntry>>> {
        let stored = self.load_meta(keys)?;
        if let Some(anchor) = &self.anchor {
            let last = anchor.last(&self.header.vault_id)?;
            if stored.meta.generation < last {
                return Err(Error::Corrupt(format!(
                    "the Keyvault was rolled back (its generation {} is below the \
                     recorded {last}); refusing to load stale state",
                    stored.meta.generation
                )));
            }
        }
        Ok(stored)
    }

    fn save_meta(&mut self) -> Result<()> {
        self.save_with_delivery(&[])
    }

    fn save_with_delivery(&mut self, pending_delivery: &[AuditEntry]) -> Result<()> {
        self.persist_meta(pending_delivery, self.audit.head().clone())
    }

    fn persist_meta(
        &mut self,
        pending_delivery: &[AuditEntry],
        head: crate::audit::Head,
    ) -> Result<()> {
        let next = self.meta()?.clone();
        let generation = self.write_meta(next, pending_delivery, head)?;
        self.commit_generation(generation)
    }

    /// Seals `next` as the following generation and adopts it once the write
    /// lands. On error nothing was committed and the loaded metadata is kept.
    /// The caller finishes with [`Self::commit_generation`].
    fn write_meta(
        &mut self,
        mut next: Meta,
        pending_delivery: &[AuditEntry],
        head: crate::audit::Head,
    ) -> Result<u64> {
        next.generation += 1;
        // Preserve the sealed evidence on unrelated metadata writes, including
        // pruning on unlock. A mismatched log must never become the new anchor.
        let pending_delivery = if self.recovery_blocked {
            &self.deferred_delivery[..]
        } else {
            next.audit_head = head;
            pending_delivery
        };
        let plain = Zeroizing::new(if pending_delivery.is_empty() {
            serde_json::to_vec(&next)?
        } else {
            serde_json::to_vec(&StoredMeta {
                meta: &next,
                pending_delivery,
            })?
        });
        // What could not be read back must not replace what can.
        if plain.len() > MAX_ITEM_BYTES {
            return Err(Error::Invalid(format!(
                "the Keyvault's index is {} bytes; the limit is {MAX_ITEM_BYTES}",
                plain.len()
            )));
        }
        let keys = self.keys.as_ref().ok_or(Error::Locked)?;
        let sealed = crypto::seal(&keys.meta, &meta_aad(&self.header.vault_id), &plain)?;
        write_private(&self.meta_path(), &serde_json::to_vec(&sealed)?)?;
        let generation = next.generation;
        self.meta = Some(next);
        Ok(generation)
    }

    /// Makes the `meta.sealed` rename durable, then advances the external
    /// anti-rollback high-water mark (red-team F5). The order matters: if a
    /// power cut kept the mark but lost the rename, the vault would be refused
    /// as rolled back for good.
    fn commit_generation(&self, generation: u64) -> Result<()> {
        sync_replaced(&self.meta_path())?;
        if let Some(anchor) = &self.anchor {
            anchor.record(&self.header.vault_id, generation)?;
        }
        Ok(())
    }

    fn write_meta_with_deferred(&mut self, draft: Meta) -> Result<MetaCommit> {
        let plan = if !self.recovery_blocked && !self.deferred_delivery.is_empty() {
            // The kill switch, revocations, and upserts must persist even when
            // the log is unwritable. Keep the remaining plan with the changed
            // index.
            Some(self.prepare_delivery(std::iter::empty())?)
        } else {
            None
        };
        let head = self.audit.head().clone();
        let pending = plan.as_deref().unwrap_or(&[]);
        let generation = self.write_meta(draft, pending, head)?;
        Ok(MetaCommit { generation, plan })
    }

    fn finish_meta_commit(&mut self, commit: MetaCommit) -> Result<()> {
        self.commit_generation(commit.generation)?;
        if let Some(plan) = commit.plan {
            self.try_delivery_recovery(plan);
        }
        Ok(())
    }

    /// The metadata (unlocked only).
    pub fn meta(&self) -> Result<&Meta> {
        self.meta.as_ref().ok_or(Error::Locked)
    }

    /// Mutates and persists the metadata.
    pub fn update_meta<T>(&mut self, f: impl FnOnce(&mut Meta) -> Result<T>) -> Result<T> {
        let mut draft = self.meta()?.clone();
        let out = f(&mut draft)?;
        let commit = self.write_meta_with_deferred(draft)?;
        self.finish_meta_commit(commit)?;
        Ok(out)
    }

    /// Adds a protector (unlocked only).
    pub fn add_protector(&mut self, protector: &dyn Protector) -> Result<ProtectorRecord> {
        let rec = protector.enroll(&self.header.vault_id, &self.keys()?.vmk)?;
        let mut header = self.header.clone();
        header.protectors.push(rec.clone());
        self.commit_header(header)?;
        Ok(rec)
    }

    /// Removes a protector record (never the last one).
    pub fn remove_protector(&mut self, id: &str) -> Result<ProtectorRecord> {
        self.keys()?;
        if self.header.protectors.len() <= 1 {
            return Err(Error::Invalid("cannot remove the last protector".into()));
        }
        let idx = self
            .header
            .protectors
            .iter()
            .position(|r| r.id == id)
            .ok_or_else(|| Error::NotFound(format!("protector {id}")))?;
        let mut header = self.header.clone();
        let rec = header.protectors.remove(idx);
        self.commit_header(header)?;
        Ok(rec)
    }

    fn item_path(&self, id: &str) -> Result<PathBuf> {
        if !valid_id(id) {
            return Err(Error::Invalid(format!("bad item id {id:?}")));
        }
        Ok(self.dir.join("items").join(format!("{id}.sealed")))
    }

    fn blob_path(&self, hash: &str) -> Result<PathBuf> {
        if !valid_hash(hash) {
            return Err(Error::Invalid(format!("bad blob hash {hash:?}")));
        }
        Ok(self.dir.join("blobs").join(format!("{hash}.sealed")))
    }

    /// Seals `bytes` as a content-addressed blob and returns its SHA-256
    /// (hex). The same bytes are stored once, however many items name them. A
    /// stored copy that no longer reads back is replaced.
    pub fn put_blob(&self, bytes: &[u8]) -> Result<String> {
        let keys = self.keys()?;
        if bytes.len() > MAX_ITEM_BYTES {
            return Err(Error::Invalid(format!(
                "a file of {} bytes is over the {MAX_ITEM_BYTES} byte limit",
                bytes.len()
            )));
        }
        let hash = hex::encode(crypto::sha256(bytes));
        let path = self.blob_path(&hash)?;
        if self.read_blob(&hash).is_err() {
            private_dir(&self.dir.join("blobs"))?;
            let sealed = crypto::seal(&keys.blob, &blob_aad(&self.header.vault_id, &hash), bytes)?;
            write_private(&path, &serde_json::to_vec(&sealed)?)?;
        }
        // Before the durable index names it. A blob already there may be left
        // from a call that failed at this very step.
        sync_replaced(&path)?;
        Ok(hash)
    }

    /// Reads a blob, checking it against its own name.
    pub fn read_blob(&self, hash: &str) -> Result<Zeroizing<Vec<u8>>> {
        let keys = self.keys()?;
        let raw = read_private(&self.blob_path(hash)?, MAX_SEALED_BYTES)?;
        let sealed: Sealed = serde_json::from_slice(&raw)
            .map_err(|e| Error::Corrupt(format!("blob {hash}: {e}")))?;
        let plain = crypto::open(&keys.blob, &blob_aad(&self.header.vault_id, hash), &sealed)
            .map_err(|_| Error::Corrupt(format!("blob {hash} does not authenticate")))?;
        if !crypto::ct_eq(
            hex::encode(crypto::sha256(&plain)).as_bytes(),
            hash.as_bytes(),
        ) {
            return Err(Error::Corrupt(format!(
                "blob {hash} does not match its name (swapped)"
            )));
        }
        Ok(plain)
    }

    /// A payload with a big file's bytes put back inline, for delivery.
    pub fn inline_blobs(&self, payload: &ItemPayload) -> Result<ItemPayload> {
        use base64::Engine as _;
        if payload.schema != crate::record::FILE_V1 {
            return Ok(payload.clone());
        }
        let mut f: crate::record::FileRecord = serde_json::from_str(&payload.record)
            .map_err(|_| Error::Corrupt("a file record is not valid".into()))?;
        if let Some(hash) = f.blob.take() {
            let bytes = self.read_blob(&hash)?;
            f.content = Some(base64::engine::general_purpose::STANDARD.encode(bytes.as_slice()));
        }
        Ok(payload.with_record(serde_json::to_string(&f)?))
    }

    /// Moves a big file's bytes out of its record into a blob (the record
    /// then names the hash); anything else is stored as it is.
    fn externalize(&self, meta: &mut ItemMeta, payload: ItemPayload) -> Result<ItemPayload> {
        use base64::Engine as _;
        meta.blob = None;
        if payload.schema != crate::record::FILE_V1 {
            return Ok(payload);
        }
        let mut f: crate::record::FileRecord = serde_json::from_str(&payload.record)
            .map_err(|_| Error::Invalid("a file record is not valid".into()))?;
        let Some(content) = f.content.clone().map(Zeroizing::new) else {
            meta.blob = f.blob.clone();
            return Ok(payload);
        };
        let bytes = Zeroizing::new(
            base64::engine::general_purpose::STANDARD
                .decode(content.as_bytes())
                .map_err(|_| Error::Invalid("a file record is not base64".into()))?,
        );
        if bytes.len() <= crate::record::INLINE_FILE_LIMIT {
            return Ok(payload);
        }
        let hash = self.put_blob(&bytes)?;
        f.content = None;
        f.blob = Some(hash.clone());
        meta.blob = Some(hash);
        Ok(payload.with_record(serde_json::to_string(&f)?))
    }

    /// Deletes blobs no item names any more.
    fn gc_blobs(&self) -> Result<()> {
        let dir = self.dir.join("blobs");
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return Ok(());
        };
        let live: std::collections::HashSet<&str> = self
            .meta()?
            .items
            .values()
            .filter_map(|i| i.blob.as_deref())
            .collect();
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let unused = name
                .strip_suffix(".sealed")
                .is_some_and(|hash| !live.contains(hash));
            if unused || is_temporary(&name) {
                let _ = shred(&e.path());
            }
        }
        Ok(())
    }

    fn write_item(&self, id: &str, rev: u64, payload: &ItemPayload) -> Result<String> {
        let keys = self.keys()?;
        let vid = &self.header.vault_id;
        let plain = Zeroizing::new(serde_json::to_vec(payload)?);
        if plain.len() > MAX_ITEM_BYTES {
            return Err(Error::Invalid(format!(
                "item payload is {} bytes; the limit is {MAX_ITEM_BYTES}",
                plain.len()
            )));
        }
        let item_key = SecretKey::generate()?;
        let record = ItemRecord {
            id: id.to_string(),
            rev,
            wrapped_key: crypto::seal(
                &keys.wrap,
                &item_aad(vid, id, rev, "key"),
                item_key.expose(),
            )?,
            payload: crypto::seal(&item_key, &item_aad(vid, id, rev, "payload"), &plain)?,
        };
        let bytes = serde_json::to_vec(&record)?;
        let digest = hex::encode(crypto::sha256(&bytes));
        write_private(&self.item_path(id)?, &bytes)?;
        Ok(digest)
    }

    /// Saves one item (see [`Vault::upsert_items`]) and returns its id.
    pub fn put_item(&mut self, meta: ItemMeta, payload: &ItemPayload) -> Result<String> {
        let mut out = self.upsert_items(vec![(meta, payload.clone())])?;
        Ok(out.remove(0).id)
    }

    /// Indexes as `k` the item that already holds the record of `payload`
    /// under the key an earlier build gave it, so saving the app again updates
    /// it instead of adding a second copy.
    fn claim_rekeyed(
        &self,
        index: &mut std::collections::HashMap<(String, String), String>,
        k: &(String, String),
        meta: &ItemMeta,
        payload: &ItemPayload,
    ) {
        let Some((now, before)) = crate::record::rekeyed(payload) else {
            return;
        };
        let domain = meta.domain.as_deref();
        let earlier = crate::model::unique_key(meta.kind, domain, &before, meta.path.as_deref());
        let earlier = (k.0.clone(), earlier);
        // That key also names the record it used to be merged with.
        let held = index
            .get(&earlier)
            .and_then(|id| self.read_payload(id).ok())
            .and_then(|p| crate::record::rekeyed(&p));
        if held.is_some_and(|(key, _)| key == now)
            && let Some(id) = index.remove(&earlier)
        {
            index.insert(k.clone(), id);
        }
    }

    /// Saves a batch of items, upserting by key: an item whose app and
    /// [`ItemMeta::unique_key`] already exist is updated in place (same id,
    /// same lock state and policy, same creation time), never duplicated.
    /// Later duplicates inside the batch win. The whole batch is one
    /// metadata write. `updated_ms` is bumped for every item saved again;
    /// the sealed record is rewritten only when its value changed.
    pub fn upsert_items(&mut self, items: Vec<(ItemMeta, ItemPayload)>) -> Result<Vec<Upsert>> {
        let now = crate::now_ms();
        self.settle_staged_records()?;
        // (provider, unique key) -> id, for what the vault already holds.
        let mut index: std::collections::HashMap<(String, String), String> = self
            .meta()?
            .items
            .values()
            .map(|i| ((i.provider_id.clone(), i.unique_key()), i.id.clone()))
            .collect();
        // Later duplicates win: keep the last of each key, in first-seen order.
        let mut order: Vec<(String, String)> = Vec::new();
        let mut last: std::collections::HashMap<(String, String), (ItemMeta, ItemPayload)> =
            std::collections::HashMap::new();
        for (m, p) in items {
            let k = (m.provider_id.clone(), m.unique_key());
            if !last.contains_key(&k) {
                order.push(k.clone());
            }
            last.insert(k, (m, p));
        }
        enum Change {
            New(Box<ItemMeta>),
            Saved {
                id: String,
                meta: Box<ItemMeta>,
                written: Option<(u64, String)>,
            },
        }
        let mut changes = Vec::new();
        let mut created_files: Vec<String> = Vec::new();
        // Sealed records this batch overwrote, restored if it never commits.
        let mut overwritten: Vec<(String, Backup)> = Vec::new();
        let mut out = Vec::new();
        let fail = |this: &Self, files: &[String], old: &[(String, Backup)], e: Error| -> Error {
            for id in files {
                if let Ok(p) = this.item_path(id) {
                    let _ = std::fs::remove_file(p);
                }
            }
            let mut unrestored = Vec::new();
            for (id, backup) in old {
                if let Err(restore) = this.item_path(id).and_then(|p| backup.restore(&p)) {
                    unrestored.push(format!("{id} ({restore})"));
                }
            }
            if unrestored.is_empty() {
                e
            } else {
                Error::Corrupt(format!(
                    "{e}; restoring overwritten items also failed: {}",
                    unrestored.join(", ")
                ))
            }
        };
        for k in &order {
            if !index.contains_key(k) {
                let (meta, payload) = &last[k];
                self.claim_rekeyed(&mut index, k, meta, payload);
            }
        }
        for k in order {
            let (mut meta, payload) = last.remove(&k).expect("keyed above");
            meta.updated_ms = now;
            let payload = match self.externalize(&mut meta, payload) {
                Ok(p) => p,
                Err(e) => return Err(fail(self, &created_files, &overwritten, e)),
            };
            match index.get(&k).cloned() {
                Some(id) => {
                    let cur = self.meta()?.items[&id].clone();
                    let same = self
                        .read_payload(&id)
                        .map(|p| p == payload)
                        .unwrap_or(false);
                    let written = if same {
                        None
                    } else {
                        let rev = cur.rev + 1;
                        match self.item_path(&id).and_then(|p| Backup::take(&p)) {
                            Ok(backup) => overwritten.push((id.clone(), backup)),
                            Err(e) => return Err(fail(self, &created_files, &overwritten, e)),
                        }
                        match self.write_item(&id, rev, &payload) {
                            Ok(d) => Some((rev, d)),
                            Err(e) => return Err(fail(self, &created_files, &overwritten, e)),
                        }
                    };
                    out.push(Upsert {
                        id: id.clone(),
                        outcome: if same {
                            UpsertOutcome::Unchanged
                        } else {
                            UpsertOutcome::Updated
                        },
                    });
                    changes.push(Change::Saved {
                        id,
                        meta: Box::new(meta),
                        written,
                    });
                }
                None => {
                    let id = match crypto::random_id() {
                        Ok(id) => id,
                        Err(e) => return Err(fail(self, &created_files, &overwritten, e)),
                    };
                    let digest = match self.write_item(&id, 1, &payload) {
                        Ok(d) => d,
                        Err(e) => return Err(fail(self, &created_files, &overwritten, e)),
                    };
                    created_files.push(id.clone());
                    meta.id = id.clone();
                    meta.rev = 1;
                    meta.record_digest = digest;
                    meta.created_ms = now;
                    index.insert(k, id.clone());
                    out.push(Upsert {
                        id,
                        outcome: UpsertOutcome::Created,
                    });
                    changes.push(Change::New(Box::new(meta)));
                }
            }
        }
        let mut draft = self.meta()?.clone();
        let res = (|m: &mut Meta| -> Result<()> {
            for c in changes {
                match c {
                    Change::New(meta) => {
                        m.items.insert(meta.id.clone(), *meta);
                    }
                    Change::Saved { id, meta, written } => {
                        let it = m
                            .items
                            .get_mut(&id)
                            .ok_or_else(|| Error::NotFound(format!("item {id}")))?;
                        // Facts about the secret refresh; the user's choices
                        // (the lock, targets, lifetime) and identity stay. The
                        // key differs only for a record saved under an earlier
                        // form of it.
                        it.key = meta.key;
                        it.updated_ms = meta.updated_ms;
                        it.session = meta.session;
                        it.expires_ms = meta.expires_ms;
                        it.bytes = meta.bytes;
                        it.blob = meta.blob.clone();
                        it.path = meta.path.clone();
                        it.app_display = meta.app_display;
                        it.source = meta.source;
                        if let Some((rev, digest)) = written {
                            it.rev = rev;
                            it.record_digest = digest;
                        }
                    }
                }
            }
            Ok(())
        })(&mut draft)
        .and_then(|()| {
            // Persist `items/` additions and renames before `meta.sealed`
            // references them.
            if !created_files.is_empty() || !overwritten.is_empty() {
                sync_dir(&self.dir.join("items"))?;
            }
            self.write_meta_with_deferred(draft)
        });
        let commit = match res {
            Ok(commit) => commit,
            Err(e) => return Err(fail(self, &created_files, &overwritten, e)),
        };
        // The committed index now references every written payload, so a
        // later failure must not delete or restore them. This also persists
        // the `meta.sealed` rename before `Backup::discard` unlinks any
        // `.prev` record the previous index still trusts.
        self.finish_meta_commit(commit)?;
        let mut discard_err = None;
        for (_, backup) in &overwritten {
            if let Err(e) = backup.discard()
                && discard_err.is_none()
            {
                discard_err = Some(e);
            }
        }
        let gc = self.gc_blobs();
        if let Some(e) = discard_err {
            return Err(e);
        }
        gc?;
        Ok(out)
    }

    /// Settles records an interrupted upsert staged (`.<id>.sealed.<random>.prev`).
    /// A staged record the sealed index still references replaces an uncommitted
    /// one; every other staged record is removed, so a replaced or deleted item's
    /// old record does not outlive it.
    fn settle_staged_records(&self) -> Result<()> {
        let meta = self.meta()?;
        let entries = match std::fs::read_dir(self.dir.join("items")) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let holds = |bytes: &[u8], digest: &str| {
            crypto::ct_eq(
                hex::encode(crypto::sha256(bytes)).as_bytes(),
                digest.as_bytes(),
            )
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !(name.starts_with('.') && name.ends_with(".prev")) {
                continue;
            }
            let staged = entry.path();
            let indexed = name[1..]
                .split_once(".sealed.")
                .and_then(|(id, _)| Some((self.item_path(id).ok()?, meta.items.get(id)?)));
            // When the current record is the committed one the staged record is
            // obsolete. Otherwise the staged record must be read before it can
            // be discarded, and restored when it is the committed one.
            if let Some((path, item)) = indexed
                && !read_private(&path, MAX_SEALED_BYTES)
                    .is_ok_and(|bytes| holds(&bytes, &item.record_digest))
                && holds(
                    &read_private(&staged, MAX_SEALED_BYTES).map_err(|e| {
                        Error::Corrupt(format!(
                            "could not read the staged record {}: {e}",
                            staged.display()
                        ))
                    })?,
                    &item.record_digest,
                )
            {
                // Keep the staged record (the only one the index trusts) until
                // it is back in place.
                std::fs::rename(&staged, &path).map_err(|e| {
                    Error::Corrupt(format!(
                        "could not restore {} from {}: {e}",
                        path.display(),
                        staged.display()
                    ))
                })?;
            }
            match std::fs::remove_file(&staged) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(Error::Corrupt(format!(
                        "could not remove the staged record {}: {e}",
                        staged.display()
                    )));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Shreds every item record, and deletes every blob, the index does not
    /// name: a delete that stopped once its index was written, or an upsert
    /// that stopped before. Also what a write that stopped before its rename
    /// left: a whole sealed file under a temporary name. Nothing else would
    /// remove them, since a second delete no longer finds the item. The vault
    /// has one writer, so no write is under way. Call it only once the index is
    /// durable. What cannot be removed does not keep the vault shut; the next
    /// call tries again.
    fn shred_unindexed_records(&self) {
        let sweep = || -> Result<()> {
            let meta = self.meta()?;
            for entry in std::fs::read_dir(&self.dir)? {
                let entry = entry?;
                if is_temporary(&entry.file_name().to_string_lossy())
                    && let Err(e) = shred(&entry.path())
                {
                    tracing::warn!(error = %e, "an unfinished Keyvault write is still there");
                }
            }
            for entry in std::fs::read_dir(self.dir.join("items"))? {
                let entry = entry?;
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let deleted = name
                    .strip_suffix(".sealed")
                    .is_some_and(|id| valid_id(id) && !meta.items.contains_key(id));
                if (deleted || is_temporary(&name))
                    && let Err(e) = shred(&entry.path())
                {
                    tracing::warn!(error = %e, "a deleted Keyvault item's record is still there");
                }
            }
            self.gc_blobs()
        };
        if let Err(e) = sweep() {
            tracing::warn!(error = %e, "could not look for deleted Keyvault items' records");
        }
    }

    /// Decrypts an item's payload after checking its record against the
    /// sealed index (digest and revision).
    pub fn read_payload(&self, id: &str) -> Result<ItemPayload> {
        let keys = self.keys()?;
        let meta = self
            .meta()?
            .items
            .get(id)
            .ok_or_else(|| Error::NotFound(format!("item {id}")))?;
        let bytes = read_private(&self.item_path(id)?, MAX_SEALED_BYTES)?;
        if !crypto::ct_eq(
            hex::encode(crypto::sha256(&bytes)).as_bytes(),
            meta.record_digest.as_bytes(),
        ) {
            return Err(Error::Corrupt(format!(
                "item {id} does not match the sealed index (swapped or rolled back)"
            )));
        }
        let rec: ItemRecord = serde_json::from_slice(&bytes)
            .map_err(|e| Error::Corrupt(format!("item {id}: {e}")))?;
        if rec.id != id || rec.rev != meta.rev {
            return Err(Error::Corrupt(format!(
                "item {id} has the wrong id or revision"
            )));
        }
        let vid = &self.header.vault_id;
        let raw_key = crypto::open(
            &keys.wrap,
            &item_aad(vid, id, rec.rev, "key"),
            &rec.wrapped_key,
        )?;
        let item_key = SecretKey::from_bytes(&raw_key)?;
        let plain = crypto::open(
            &item_key,
            &item_aad(vid, id, rec.rev, "payload"),
            &rec.payload,
        )?;
        serde_json::from_slice(&plain)
            .map_err(|e| Error::Corrupt(format!("item {id} payload: {e}")))
    }

    /// Remembers site icons (site to base64 PNG), one metadata write. The
    /// map stays bounded.
    pub fn set_favicons(&mut self, icons: Vec<(String, String)>) -> Result<()> {
        const MAX: usize = 1024;
        if icons.is_empty() {
            return Ok(());
        }
        self.update_meta(|m| {
            for (site, png) in icons {
                if m.favicons.len() < MAX || m.favicons.contains_key(&site) {
                    m.favicons.insert(site, png);
                }
            }
            Ok(())
        })
    }

    /// Deletes an item (crypto-shredded: the record, with its wrapped key,
    /// is removed) and drops it from grants and rules.
    pub fn delete_item(&mut self, id: &str) -> Result<ItemMeta> {
        self.delete_items(&[id.to_string()])
            .map(|mut v| v.remove(0))
    }

    /// Deletes several items with one metadata write. Fails, deleting
    /// nothing, when any id is unknown.
    pub fn delete_items(&mut self, ids: &[String]) -> Result<Vec<ItemMeta>> {
        let mut seen = std::collections::HashSet::new();
        let ids: Vec<String> = ids
            .iter()
            .filter(|i| seen.insert(i.as_str()))
            .cloned()
            .collect();
        let ids = ids.as_slice();
        let paths = ids
            .iter()
            .map(|i| self.item_path(i))
            .collect::<Result<Vec<_>>>()?;
        let removed = self.update_meta(|m| {
            let mut removed = Vec::new();
            for id in ids {
                let it = m
                    .items
                    .remove(id)
                    .ok_or_else(|| Error::NotFound(format!("item {id}")))?;
                removed.push(it);
            }
            for g in &mut m.grants {
                g.items.retain(|i| !ids.contains(i));
                if g.items.is_empty() {
                    g.revoked = true;
                }
            }
            for r in &mut m.rules {
                r.items.retain(|i| !ids.contains(i));
            }
            m.rules.retain(|r| !r.items.is_empty());
            // An icon goes with the last item of its site.
            let live: std::collections::HashSet<String> = m
                .items
                .values()
                .filter_map(|i| i.domain.as_deref().map(crate::record::site_of))
                .collect();
            m.favicons.retain(|site, _| live.contains(site));
            Ok(removed)
        })?;
        // The index no longer names any of them, so nothing would come back
        // for the rest: one that fails must not keep the others.
        let mut failed = None;
        for path in &paths {
            if let Err(e) = shred(path) {
                failed = Some(e);
            }
        }
        // An interrupted upsert's staged record would outlive the delete, and
        // so would what an earlier interrupted delete left.
        self.settle_staged_records()?;
        self.shred_unindexed_records();
        if let Some(e) = failed {
            return Err(e.into());
        }
        Ok(removed)
    }

    /// Appends an audit event (MAC'd when unlocked) and re-anchors the head
    /// in the sealed metadata.
    pub fn audit(&mut self, event: AuditEvent) -> Result<AuditEntry> {
        self.finish_deferred_delivery()?;
        let key = self.keys.as_ref().map(|k| &k.audit);
        let entry = self.audit.append(event, key)?;
        if self.keys.is_some() {
            self.save_meta()?;
        }
        Ok(entry)
    }

    /// Notes entries missing from the log before anything is written: the
    /// next write seals the log as it is, and with it this note, so cutting
    /// the log cannot become the state the vault vouches for.
    fn note_audit_loss(&mut self) -> Result<()> {
        let key = &self.keys.as_ref().ok_or(Error::Locked)?.audit;
        let meta = self.meta.as_mut().ok_or(Error::Locked)?;
        if meta.audit_loss.is_none()
            && let Some(intact) = self.audit.lost_before(key, &meta.audit_head)?
        {
            let anchored = meta.audit_head.seq;
            tracing::warn!(intact, anchored, "keyvault audit log lost entries");
            meta.audit_loss = Some(crate::model::AuditLoss { anchored, intact });
        }
        Ok(())
    }

    // Only an exact prefix of the sealed plan may be resumed. A damaged
    // log must stay visible to verify_audit, just as on an ordinary unlock.
    fn resume_delivery(&mut self, pending: Vec<AuditEntry>) -> Result<()> {
        let base = &self.meta.as_ref().ok_or(Error::Locked)?.audit_head;
        let key = &self.keys.as_ref().ok_or(Error::Locked)?.audit;
        let Some(done) = self.audit.delivery_prefix(key, base, &pending)? else {
            self.recovery_blocked = true;
            self.deferred_delivery = pending;
            return Ok(());
        };
        if done > 0
            && let Err(e) = self.audit.sync()
        {
            tracing::warn!(error = %e, "keyvault audit sync failed");
            self.recovery_blocked = true;
            self.deferred_delivery = pending;
            return Ok(());
        }
        if self.audit.head().seq > base.seq + done as u64 {
            if done == pending.len() {
                // Close the plan at its last authenticated entry. A later
                // locked event stays outside the anchor until a normal save.
                let original = base.clone();
                if let Err(e) = self.persist_meta(&[], pending[done - 1].head()) {
                    tracing::warn!(error = %e, "keyvault audit close deferred");
                    self.meta.as_mut().ok_or(Error::Locked)?.audit_head = original;
                    self.recovery_blocked = true;
                    self.deferred_delivery = pending;
                }
                return Ok(());
            }
            self.deferred_delivery = pending.into_iter().skip(done).collect();
            return Ok(());
        }
        self.try_delivery_recovery(pending);
        Ok(())
    }

    fn stage_deferred_delivery(&mut self) -> Result<Vec<AuditEntry>> {
        let pending = self.prepare_delivery(std::iter::empty())?;
        self.save_with_delivery(&pending)?;
        Ok(pending)
    }

    fn append_deferred_delivery(&mut self, pending: Vec<AuditEntry>) -> Result<()> {
        // Keep the original plan and anchor across later metadata updates
        // until a fresh unlock can determine how much reached disk.
        let anchor = self.meta()?.audit_head.clone();
        if let Err(error) = self.complete_delivery(&pending) {
            self.meta.as_mut().ok_or(Error::Locked)?.audit_head = anchor;
            self.recovery_blocked = true;
            self.deferred_delivery = pending;
            return Err(error);
        }
        self.deferred_delivery.clear();
        Ok(())
    }

    fn try_delivery_recovery(&mut self, plan: Vec<AuditEntry>) {
        if let Err(e) = self.append_deferred_delivery(plan) {
            tracing::warn!(error = %e, "keyvault audit recovery deferred");
        }
    }

    fn finish_deferred_delivery(&mut self) -> Result<()> {
        if self.recovery_blocked {
            return Err(Error::Corrupt(
                "delivery audit incomplete; verify the log and reopen the vault".into(),
            ));
        }
        if self.deferred_delivery.is_empty() {
            return Ok(());
        }
        let plan = self.stage_deferred_delivery()?;
        self.append_deferred_delivery(plan)
    }

    fn complete_delivery(&mut self, rest: &[AuditEntry]) -> Result<()> {
        let written = self.audit.head().seq;
        for entry in rest.iter().skip_while(|e| e.seq <= written) {
            if let Err(err) = self.audit.append_prepared(entry) {
                // A short write can leave an incomplete line. Never append a
                // second copy if the write completed but its sync failed.
                let check = self
                    .audit
                    .verify(Some(&self.keys()?.audit), Some(self.audit.head()))?;
                if !check.ok() {
                    return Err(err);
                }
                if entry.seq > self.audit.head().seq {
                    self.audit.append_prepared(entry)?;
                } else {
                    self.audit.sync()?;
                }
            }
        }
        match self.save_meta() {
            Err(Error::Io(_)) => self.save_meta(),
            result => result,
        }
    }

    fn prepare_delivery(
        &self,
        events: impl IntoIterator<Item = AuditEvent>,
    ) -> Result<Vec<AuditEntry>> {
        let key = &self.keys()?.audit;
        let mut head = if self.recovery_blocked {
            self.meta()?.audit_head.clone()
        } else {
            self.audit.head().clone()
        };
        let mut pending = Vec::new();
        for e in &self.deferred_delivery {
            let entry = if self.recovery_blocked {
                e.clone()
            } else {
                AuditLog::prepare_at(&head, e.event.clone(), Some(key), e.ts_ms)
            };
            head = entry.head();
            pending.push(entry);
        }
        for event in events {
            let entry = AuditLog::prepare(&head, event, Some(key));
            if serde_json::to_vec(&entry)?.len() >= crate::audit::MAX_LINE_BYTES {
                tracing::warn!("keyvault audit entry too large");
                continue;
            }
            head = entry.head();
            pending.push(entry);
        }
        Ok(pending)
    }

    pub(crate) fn record_delivery(
        &mut self,
        events: impl IntoIterator<Item = AuditEvent>,
        update: impl FnOnce(&mut Meta),
    ) -> Result<()> {
        // Another authorized import may have finished while the audit log
        // was unavailable. Track both imports so either can still be wiped.
        let pending = self.prepare_delivery(events)?;
        update(self.meta.as_mut().ok_or(Error::Locked)?);
        if self.recovery_blocked {
            self.deferred_delivery = pending;
            return self.save_meta();
        }
        if let Err(error) = self.save_with_delivery(&pending) {
            // The rename can succeed before the generation anchor fails.
            self.deferred_delivery = pending;
            return Err(error);
        }
        if !pending.is_empty() {
            self.try_delivery_recovery(pending);
        }
        Ok(())
    }

    /// Recent audit entries.
    pub fn audit_tail(&self, limit: usize) -> Result<Vec<AuditEntry>> {
        self.audit.tail(limit)
    }

    /// Verifies the audit chain against the key and the anchored head.
    pub fn verify_audit(&self) -> Result<Verification> {
        let keys = self.keys()?;
        let meta = self.meta()?;
        let mut result = self
            .audit
            .verify(Some(&keys.audit), Some(&meta.audit_head))?;
        if result.ok()
            && let Some(loss) = &meta.audit_loss
        {
            result.tamper = Some(crate::audit::Tamper {
                line: loss.intact + 1,
                reason: format!(
                    "the log once ended at {} but the vault had anchored {} (truncated)",
                    loss.intact, loss.anchored
                ),
            });
        }
        if result.ok() && !self.deferred_delivery.is_empty() {
            result.tamper = Some(crate::audit::Tamper {
                line: result.entries + 1,
                reason: "delivery audit incomplete".into(),
            });
        }
        Ok(result)
    }
}

/// The record an upsert replaces, kept on disk under a staged name until the
/// batch commits, so a crash before the commit can still restore it. A hard
/// link keeps it without copying, so restoring needs no free space.
enum Backup {
    /// No record was on disk (an already-missing item); restoring removes the new one.
    Absent,
    Staged(PathBuf),
}

impl Backup {
    fn take(path: &Path) -> Result<Self> {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("item");
        let staged = path.with_file_name(format!(".{name}.{}.prev", crypto::random_id()?));
        let staged = match std::fs::hard_link(path, &staged) {
            Ok(()) => staged,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Backup::Absent),
            // A filesystem without hard links: stage a durable copy, or refuse
            // the replacement when even that fails.
            Err(_) => match std::fs::read(path) {
                Ok(bytes) => {
                    write_private(&staged, &bytes)?;
                    staged
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Backup::Absent),
                Err(e) => return Err(e.into()),
            },
        };
        // Persist the staged directory entry before the caller replaces `path`
        // so a power loss cannot reorder the rename ahead of the backup.
        if let Err(e) = sync_dir(parent_dir(&staged)) {
            let _ = std::fs::remove_file(&staged);
            return Err(e);
        }
        Ok(Backup::Staged(staged))
    }

    fn restore(&self, path: &Path) -> Result<()> {
        match self {
            Backup::Absent => match std::fs::remove_file(path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                _ => Ok(()),
            },
            Backup::Staged(staged) => {
                std::fs::rename(staged, path)?;
                // Renaming a link onto another name of the same file is a
                // no-op that leaves both names (the write failed before
                // replacing `path`), so drop the staged name explicitly.
                match std::fs::remove_file(staged) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                    _ => Ok(()),
                }
            }
        }
    }

    fn discard(&self) -> Result<()> {
        if let Backup::Staged(staged) = self
            && let Err(e) = std::fs::remove_file(staged)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(Error::Corrupt(format!(
                "could not remove the staged record {}: {e}",
                staged.display()
            )));
        }
        Ok(())
    }
}

/// The order of durability steps on this thread, and a switch to fail syncs.
#[cfg(test)]
pub(crate) mod io_trace {
    use std::cell::{Cell, RefCell};
    use std::path::Path;

    thread_local! {
        static STEPS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
        static FAIL_SYNC: Cell<bool> = const { Cell::new(false) };
    }

    pub(crate) fn push(step: &str, path: &Path) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        STEPS.with_borrow_mut(|s| s.push(format!("{step} {name}")));
    }

    pub(crate) fn sync(path: &Path) -> std::io::Result<()> {
        if FAIL_SYNC.get() {
            return Err(std::io::Error::other("injected sync failure"));
        }
        push("sync", path);
        Ok(())
    }

    pub(crate) fn fail_sync(on: bool) {
        FAIL_SYNC.set(on);
    }

    /// The steps since the last call.
    pub(crate) fn take() -> Vec<String> {
        STEPS.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::KdfParams;
    use crate::model::{ItemKind, ItemPolicy};
    use crate::protector::{PassphraseProtector, RecoveryKey, RecoveryProtector};

    pub(crate) fn pp() -> PassphraseProtector {
        PassphraseProtector::with_params("correct horse battery", KdfParams::for_tests().unwrap())
    }

    pub(crate) fn sample_meta() -> ItemMeta {
        let mut m = ItemMeta::draft(
            ItemKind::Cookie,
            "chrome",
            "Google Chrome",
            Some("github.com"),
            "user_session",
        );
        m.source = "Default".into();
        m.policy = ItemPolicy::default();
        m
    }

    /// A cookie payload whose value is `fixture-<tag>`.
    pub(crate) fn sample_payload(tag: &str) -> ItemPayload {
        ItemPayload {
            provider_id: "chrome".into(),
            scope: "full".into(),
            schema: crate::record::COOKIE_V1.into(),
            record: format!(r#"{{"fixture":"{tag}"}}"#),
        }
    }

    #[test]
    fn create_unlock_items_and_persistence() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let rk = RecoveryKey::generate().unwrap();
        let mut v = Vault::create(&dir, &[&pp(), &RecoveryProtector(rk.clone())]).unwrap();
        let id = v.put_item(sample_meta(), &sample_payload("a")).unwrap();
        assert_eq!(v.read_payload(&id).unwrap(), sample_payload("a"));
        v.put_item(sample_meta(), &sample_payload("b")).unwrap();
        assert_eq!(v.meta().unwrap().items[&id].rev, 2);
        drop(v);

        let mut v = Vault::open(&dir).unwrap();
        assert!(!v.is_unlocked());
        assert!(matches!(v.read_payload(&id), Err(Error::Locked)));
        assert!(matches!(
            v.unlock(&PassphraseProtector::new("wrong passphrase!")),
            Err(Error::WrongCredential)
        ));
        v.unlock(&RecoveryProtector(RecoveryKey::parse(rk.reveal()).unwrap()))
            .unwrap();
        assert_eq!(v.read_payload(&id).unwrap(), sample_payload("b"));
        v.lock();
        v.unlock(&pp()).unwrap();
        let removed = v.delete_item(&id).unwrap();
        assert_eq!(removed.domain.as_deref(), Some("github.com"));
        assert!(!dir.join("items").join(format!("{id}.sealed")).exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir), 0o700);
            assert_eq!(mode(&dir.join("vault.json")), 0o600);
            assert_eq!(mode(&dir.join("meta.sealed")), 0o600);
        }
    }

    #[test]
    fn no_plaintext_on_disk() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let mut v = Vault::create(&dir, &[&pp()]).unwrap();
        v.put_item(sample_meta(), &sample_payload("PLAINTEXT-MARKER"))
            .unwrap();
        for entry in walk(&dir) {
            let bytes = std::fs::read(&entry).unwrap();
            let hay = String::from_utf8_lossy(&bytes);
            assert!(
                !hay.contains("github.com"),
                "{} leaks metadata",
                entry.display()
            );
            assert!(
                !hay.contains("fixture-PLAINTEXT"),
                "{} leaks payload",
                entry.display()
            );
            assert!(
                !hay.contains(&crypto::b64_encode(b"fixture-PLAINTEXT-MARKER")),
                "{} leaks payload",
                entry.display()
            );
        }
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut out = vec![];
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            if e.path().is_dir() {
                out.extend(walk(&e.path()));
            } else {
                out.push(e.path());
            }
        }
        out
    }

    #[test]
    fn verify_refuses_a_planted_protector() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let rk = RecoveryKey::generate().unwrap();
        drop(Vault::create(&dir, &[&RecoveryProtector(rk.clone())]).unwrap());

        // Someone who can write vault.json adds a passphrase of their own,
        // around a key of their own.
        let path = dir.join("vault.json");
        let mut header: Header = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let planted = pp()
            .enroll(&header.vault_id, &SecretKey::generate().unwrap())
            .unwrap();
        header.protectors.push(planted);
        std::fs::write(&path, serde_json::to_vec(&header).unwrap()).unwrap();

        let mut v = Vault::open(&dir).unwrap();
        assert!(matches!(v.verify(&pp()), Err(Error::Corrupt(_))));
        v.unlock(&RecoveryProtector(rk)).unwrap();
        assert!(matches!(v.verify(&pp()), Err(Error::Corrupt(_))));
        assert!(v.is_unlocked());
    }

    #[test]
    fn swapped_or_rolled_back_items_are_refused() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let mut v = Vault::create(&dir, &[&pp()]).unwrap();
        let a = v.put_item(sample_meta(), &sample_payload("a")).unwrap();
        let mut other = sample_meta();
        other.key = "other".into();
        let b = v.put_item(other, &sample_payload("b")).unwrap();
        let pa = dir.join("items").join(format!("{a}.sealed"));
        let pb = dir.join("items").join(format!("{b}.sealed"));
        let old_a = std::fs::read(&pa).unwrap();
        v.put_item(sample_meta(), &sample_payload("a2")).unwrap();
        // Rollback of one item to its previous revision.
        std::fs::write(&pa, &old_a).unwrap();
        assert!(matches!(v.read_payload(&a), Err(Error::Corrupt(_))));
        // Swap b's record into a's slot.
        std::fs::copy(&pb, &pa).unwrap();
        assert!(matches!(v.read_payload(&a), Err(Error::Corrupt(_))));
        // Tampered metadata does not unlock.
        let meta = dir.join("meta.sealed");
        let mut s: Sealed = serde_json::from_slice(&std::fs::read(&meta).unwrap()).unwrap();
        let mut ct = crypto::b64_decode(&s.ct).unwrap();
        ct[3] ^= 0x40;
        s.ct = crypto::b64_encode(&ct);
        std::fs::write(&meta, serde_json::to_vec(&s).unwrap()).unwrap();
        let mut v2 = Vault::open(&dir).unwrap();
        assert!(matches!(v2.unlock(&pp()), Err(Error::Corrupt(_))));
    }

    fn delivery(item: &str) -> AuditEvent {
        AuditEvent {
            kind: "teleport.deliver".into(),
            actor: "t".into(),
            caller_fp: "fp".into(),
            item: Some(item.into()),
            target: Some("dev-1".into()),
            decision: "allow".into(),
            detail: String::new(),
        }
    }

    #[test]
    fn reopening_an_interrupted_delivery_finishes_only_the_missing_records() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let mut v = Vault::create(&dir, &[&pp()]).unwrap();
        let first = AuditLog::prepare(
            v.audit.head(),
            delivery("first"),
            Some(&v.keys().unwrap().audit),
        );
        let last = AuditLog::prepare(
            &first.head(),
            delivery("last"),
            Some(&v.keys().unwrap().audit),
        );
        let expected = [first, last];
        v.save_with_delivery(&expected).unwrap();
        v.audit.append_prepared(&expected[0]).unwrap();
        drop(v);

        for _ in 0..2 {
            let mut reopened = Vault::open(&dir).unwrap();
            reopened.unlock(&pp()).unwrap();
            assert_eq!(reopened.audit_tail(3).unwrap(), expected);
            assert!(reopened.verify_audit().unwrap().ok());
        }
    }

    #[test]
    fn locked_attempt_survives_restart_before_the_next_metadata_write() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let mut v = Vault::create(&dir, &[&pp()]).unwrap();
        let entry = AuditLog::prepare_at(
            v.audit.head(),
            delivery("last"),
            Some(&v.keys().unwrap().audit),
            42,
        );
        v.save_with_delivery(&[entry]).unwrap();
        v.lock();
        let mut denied = delivery("denied");
        denied.kind = "vault.unlock".into();
        denied.decision = "deny".into();
        denied.item = None;
        v.audit(denied.clone()).unwrap();
        drop(v);

        let mut v = Vault::open(&dir).unwrap();
        v.unlock(&pp()).unwrap();
        assert!(!v.verify_audit().unwrap().ok());
        v.update_meta(|_| Ok(())).unwrap();
        let entries = v.audit_tail(3).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].event, denied);
        assert_eq!(entries[1].event, delivery("last"));
        assert_eq!(entries[1].ts_ms, 42);
        let verified = v.verify_audit().unwrap();
        assert!(verified.ok());
        assert_eq!(verified.unauthenticated, 1);
    }

    #[test]
    fn interrupted_delivery_does_not_adopt_an_unrelated_entry() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let mut v = Vault::create(&dir, &[&pp()]).unwrap();
        let entry = AuditLog::prepare(
            v.audit.head(),
            delivery("expected"),
            Some(&v.keys().unwrap().audit),
        );
        v.save_with_delivery(&[entry]).unwrap();
        v.audit
            .append(delivery("other"), Some(&v.keys.as_ref().unwrap().audit))
            .unwrap();
        drop(v);

        let mut reopened = Vault::open(&dir).unwrap();
        reopened.unlock(&pp()).unwrap();
        assert!(!reopened.verify_audit().unwrap().ok());
        assert_eq!(reopened.audit_tail(2).unwrap().len(), 1);
        reopened
            .update_meta(|m| {
                m.settings.disabled = true;
                Ok(())
            })
            .unwrap();
        drop(reopened);
        let mut reopened = Vault::open(&dir).unwrap();
        reopened.unlock(&pp()).unwrap();
        assert!(reopened.meta().unwrap().settings.disabled);
        assert!(!reopened.verify_audit().unwrap().ok());
        assert!(reopened.audit(delivery("another")).is_err());
    }

    #[test]
    fn unrelated_partial_line_stays_visible_after_unlock() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let mut v = Vault::create(&dir, &[&pp()]).unwrap();
        let entry = AuditLog::prepare(
            v.audit.head(),
            delivery("last"),
            Some(&v.keys().unwrap().audit),
        );
        v.save_with_delivery(&[entry]).unwrap();
        drop(v);
        let path = dir.join("audit.log");
        let bad = br#"{"seq":9,"ts_ms":"#;
        std::fs::write(&path, bad).unwrap();
        let mut v = Vault::open(&dir).unwrap();
        v.unlock(&pp()).unwrap();
        assert!(!v.verify_audit().unwrap().ok());
        assert_eq!(std::fs::read(path).unwrap(), bad);
    }

    #[test]
    fn completed_imports_stay_wipeable_while_the_audit_log_is_unavailable() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let mut v = Vault::create(&dir, &[&pp()]).unwrap();
        let log = dir.join("audit.log");
        let saved = dir.join("saved.log");
        std::fs::rename(&log, &saved).unwrap();
        for id in ["first", "second"] {
            v.record_delivery([delivery(id)], |m| {
                m.deliveries.push(crate::model::Delivery {
                    import_id: id.into(),
                    target: "local:test".into(),
                    target_id: None,
                    provider_id: "chrome".into(),
                    items: vec![id.into()],
                    revs: Default::default(),
                    caller_fp: String::new(),
                    delivered_ms: 1,
                    expires_ms: u64::MAX,
                    wiped: false,
                });
            })
            .unwrap();
        }
        std::fs::rename(&saved, &log).unwrap();
        assert!(!v.verify_audit().unwrap().ok());
        drop(v);
        let mut reopened = Vault::open(&dir).unwrap();
        reopened.unlock(&pp()).unwrap();
        let imports: Vec<_> = reopened
            .meta()
            .unwrap()
            .deliveries
            .iter()
            .filter(|d| d.live(2))
            .map(|d| d.import_id.as_str())
            .collect();
        assert_eq!(imports, ["first", "second"]);
        assert!(reopened.verify_audit().unwrap().ok());
        let entries = reopened.audit_tail(3).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].event, delivery("first"));
        assert_eq!(entries[1].event, delivery("second"));
    }

    #[test]
    fn an_oversized_delivery_does_not_drop_adjacent_audit_entries() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let mut v = Vault::create(&dir, &[&pp()]).unwrap();
        let oversized = "x".repeat(crate::audit::MAX_LINE_BYTES);
        v.record_delivery(
            vec![delivery("first"), delivery(&oversized), delivery("last")],
            |_| {},
        )
        .unwrap();
        drop(v);

        let mut v = Vault::open(&dir).unwrap();
        v.unlock(&pp()).unwrap();
        let entries = v.audit_tail(3).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].event, delivery("first"));
        assert_eq!(entries[1].event, delivery("last"));
        assert!(v.verify_audit().unwrap().ok());
    }

    #[test]
    fn audit_head_is_anchored_in_the_sealed_meta() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let mut v = Vault::create(&dir, &[&pp()]).unwrap();
        for i in 0..3 {
            v.audit(AuditEvent {
                kind: format!("test.{i}"),
                actor: "t".into(),
                caller_fp: "fp".into(),
                item: None,
                target: None,
                decision: "ok".into(),
                detail: String::new(),
            })
            .unwrap();
        }
        assert!(v.verify_audit().unwrap().ok());
        // Truncate the log behind the vault's back.
        let log = dir.join("audit.log");
        let text = std::fs::read_to_string(&log).unwrap();
        let first: String = text.lines().take(1).map(|l| format!("{l}\n")).collect();
        std::fs::write(&log, first).unwrap();
        let mut v = Vault::open(&dir).unwrap();
        v.unlock(&pp()).unwrap();
        let ver = v.verify_audit().unwrap();
        assert!(!ver.ok());
    }

    /// An unlock writes to the log and the index. Neither may make a log that
    /// was cut short the one the vault vouches for.
    #[test]
    fn a_truncated_audit_log_stays_reported_after_later_writes() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let log = dir.join("audit.log");
        let mut v = Vault::create(&dir, &[&pp()]).unwrap();
        for i in 0..3 {
            v.audit(delivery(&format!("i{i}"))).unwrap();
        }
        // What a locked vault logs is past the anchor, and no loss.
        v.lock();
        v.audit(delivery("locked")).unwrap();
        v.unlock(&pp()).unwrap();
        v.update_meta(|_| Ok(())).unwrap();
        assert!(v.verify_audit().unwrap().ok());
        drop(v);

        let text = std::fs::read_to_string(&log).unwrap();
        let first: String = text.lines().take(1).map(|l| format!("{l}\n")).collect();
        std::fs::write(&log, first).unwrap();
        let mut v = Vault::open(&dir).unwrap();
        v.unlock(&pp()).unwrap();
        v.update_meta(|_| Ok(())).unwrap();
        v.audit(delivery("after")).unwrap();
        let reported = |v: &Vault| v.verify_audit().unwrap().tamper.expect("reported");
        assert_eq!(reported(&v).line, 2);
        drop(v);

        // Nor is it forgotten, and the vault stays usable.
        let mut v = Vault::open(&dir).unwrap();
        v.unlock(&pp()).unwrap();
        v.audit(delivery("later")).unwrap();
        assert_eq!(reported(&v).line, 2);
    }

    #[test]
    fn whole_vault_rollback_is_detected_by_the_external_anchor() {
        use crate::rollback::FileGenerationAnchor;
        // The anchor lives outside the vault directory (a login-keychain item
        // in production), so restoring the directory cannot roll it back.
        let ext = tempfile::tempdir().unwrap();
        let anchor_path = ext.path().join("gen.json");
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");

        let mut v = Vault::create(&dir, &[&pp()])
            .unwrap()
            .with_anchor(Box::new(FileGenerationAnchor::new(&anchor_path)))
            .unwrap();
        let id = v.put_item(sample_meta(), &sample_payload("a")).unwrap();
        // Snapshot the sealed set at this (older) generation.
        let meta_snap = std::fs::read(dir.join("meta.sealed")).unwrap();
        let item_path = dir.join("items").join(format!("{id}.sealed"));
        let item_snap = std::fs::read(&item_path).unwrap();
        // Move the vault forward: trip the kill switch and rotate the payload.
        v.put_item(sample_meta(), &sample_payload("b")).unwrap();
        v.update_meta(|m| {
            m.settings.disabled = true;
            Ok(())
        })
        .unwrap();
        drop(v);

        // The attacker restores the older sealed set (kill switch off again,
        // old payload). Decryption still succeeds, but the generation regressed.
        std::fs::write(dir.join("meta.sealed"), &meta_snap).unwrap();
        std::fs::write(&item_path, &item_snap).unwrap();

        let mut rolled = Vault::open(&dir)
            .unwrap()
            .with_anchor(Box::new(FileGenerationAnchor::new(&anchor_path)))
            .unwrap();
        assert!(matches!(rolled.verify(&pp()), Err(Error::Corrupt(_))));
        let err = rolled.unlock(&pp());
        assert!(
            matches!(err, Err(Error::Corrupt(_))),
            "rollback must fail closed: {err:?}"
        );
        assert!(err.unwrap_err().to_string().contains("rolled back"));

        // Without the external anchor, the same rollback loads cleanly and the
        // kill switch is silently un-tripped: this is exactly what the anchor
        // exists to catch.
        let mut unguarded = Vault::open(&dir).unwrap();
        unguarded.unlock(&pp()).unwrap();
        assert!(!unguarded.meta().unwrap().settings.disabled);
    }

    /// The steps that make `name` durable, in order.
    fn durable(name: &str) -> [String; 3] {
        ["flush", "rename", "sync"].map(|step| format!("{step} {name}"))
    }

    #[test]
    fn the_index_is_durable_before_the_generation_anchor_advances() {
        use crate::rollback::FileGenerationAnchor;
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let anchor = || Box::new(FileGenerationAnchor::new(d.path().join("gen.json")));
        let saved = [durable("meta.sealed"), durable("gen.json")].concat();

        let v = Vault::create(&dir, &[&pp()]).unwrap();
        io_trace::take();
        let mut v = v.with_anchor(anchor()).unwrap();
        assert_eq!(
            io_trace::take(),
            [vec!["sync meta.sealed".into()], durable("gen.json").into()].concat()
        );

        // An ordinary save, with no delivery pending and nothing overwritten.
        v.update_meta(|m| {
            m.settings.disabled = true;
            Ok(())
        })
        .unwrap();
        assert_eq!(io_trace::take(), saved);
        v.save_meta().unwrap();
        assert_eq!(io_trace::take(), saved);

        // Unlocking may adopt an index whose writer died before syncing it.
        drop(v);
        let mut v = Vault::open(&dir).unwrap().with_anchor(anchor()).unwrap();
        v.unlock(&pp()).unwrap();
        assert_eq!(
            io_trace::take(),
            [vec!["sync meta.sealed".into()], durable("gen.json").into()].concat()
        );

        // A big file's blob is durable before the index that names it.
        let bytes = vec![1u8; crate::record::INLINE_FILE_LIMIT + 1];
        let big = crate::record::file_record("Default/History", 0o600, &bytes)
            .unwrap()
            .into_item("chrome", "Chrome", "Default", "full");
        v.upsert_items(vec![big]).unwrap();
        let steps = io_trace::take();
        let at = |prefix: &str, suffix: &str| {
            steps
                .iter()
                .position(|s| s.starts_with(prefix) && s.ends_with(suffix))
                .unwrap_or_else(|| panic!("no {prefix} {suffix} in {steps:?}"))
        };
        assert!(at("sync", ".sealed") < at("rename", "meta.sealed"));
        assert!(steps.ends_with(&saved), "{steps:?}");
    }

    #[test]
    fn a_failed_index_sync_leaves_the_generation_anchor_behind() {
        use crate::rollback::{FileGenerationAnchor, GenerationAnchor};
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let anchor = FileGenerationAnchor::new(d.path().join("gen.json"));
        let mut v = Vault::create(&dir, &[&pp()])
            .unwrap()
            .with_anchor(Box::new(FileGenerationAnchor::new(
                d.path().join("gen.json"),
            )))
            .unwrap();
        let vault_id = v.header().vault_id.clone();
        let before = v.meta().unwrap().generation;
        let old_index = std::fs::read(dir.join("meta.sealed")).unwrap();

        io_trace::fail_sync(true);
        let err = v.save_meta();
        io_trace::fail_sync(false);
        assert!(matches!(err, Err(Error::Io(_))), "{err:?}");
        assert_eq!(anchor.last(&vault_id).unwrap(), before);

        // Power is cut and the rename is lost: the old index still opens.
        drop(v);
        std::fs::write(dir.join("meta.sealed"), &old_index).unwrap();
        let mut v = Vault::open(&dir)
            .unwrap()
            .with_anchor(Box::new(anchor))
            .unwrap();
        v.unlock(&pp()).unwrap();
        assert_eq!(v.meta().unwrap().generation, before);
    }

    #[test]
    fn a_damaged_generation_anchor_refuses_to_unlock() {
        use crate::rollback::FileGenerationAnchor;
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let path = d.path().join("gen.json");
        drop(
            Vault::create(&dir, &[&pp()])
                .unwrap()
                .with_anchor(Box::new(FileGenerationAnchor::new(&path)))
                .unwrap(),
        );
        std::fs::write(&path, b"{").unwrap();
        let mut v = Vault::open(&dir)
            .unwrap()
            .with_anchor(Box::new(FileGenerationAnchor::new(&path)))
            .unwrap();
        assert!(matches!(v.verify(&pp()), Err(Error::Corrupt(_))));
        assert!(matches!(v.unlock(&pp()), Err(Error::Corrupt(_))));
        assert!(!v.is_unlocked());
        assert_eq!(std::fs::read(&path).unwrap(), b"{");
    }

    #[test]
    fn upsert_keeps_committed_payloads_when_the_anchor_write_fails() {
        use crate::rollback::FileGenerationAnchor;
        let ext = tempfile::tempdir().unwrap();
        let anchor_dir = ext.path().join("anchor");
        std::fs::create_dir(&anchor_dir).unwrap();
        let anchor_path = anchor_dir.join("gen.json");
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let mut v = Vault::create(&dir, &[&pp()])
            .unwrap()
            .with_anchor(Box::new(FileGenerationAnchor::new(&anchor_path)))
            .unwrap();
        let existing = sample_meta();
        let seed = v
            .upsert_items(vec![(existing.clone(), sample_payload("a"))])
            .unwrap();
        let e = seed[0].id.clone();
        let generation = v.meta().unwrap().generation;

        // The anchor write fails after the sealed index lands.
        std::fs::remove_dir_all(&anchor_dir).unwrap();
        let mut fresh = ItemMeta::draft(
            ItemKind::Cookie,
            "chrome",
            "Google Chrome",
            Some("github.com"),
            "_gh_sess",
        );
        fresh.source = "Default".into();
        let err = v
            .upsert_items(vec![
                (existing, sample_payload("b")),
                (fresh, sample_payload("n")),
            ])
            .unwrap_err();
        assert!(matches!(err, Error::Io(_)), "{err:?}");

        // Every committed item stays readable, in memory and after reopening.
        assert_eq!(v.meta().unwrap().generation, generation + 1);
        for vault in [&v, &{
            let mut reopened = Vault::open(&dir).unwrap();
            reopened.unlock(&pp()).unwrap();
            reopened
        }] {
            let meta = vault.meta().unwrap();
            assert_eq!(meta.items.len(), 2);
            assert_eq!(vault.read_payload(&e).unwrap(), sample_payload("b"));
            for id in meta.items.keys() {
                vault.read_payload(id).unwrap();
            }
        }
    }

    #[test]
    fn upsert_restores_overwritten_records_when_the_index_write_fails() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let mut v = Vault::create(&dir, &[&pp()]).unwrap();
        let existing = sample_meta();
        let e = v
            .upsert_items(vec![(existing.clone(), sample_payload("a"))])
            .unwrap()[0]
            .id
            .clone();
        let mut fresh = ItemMeta::draft(
            ItemKind::Cookie,
            "chrome",
            "Google Chrome",
            Some("github.com"),
            "_gh_sess",
        );
        fresh.source = "Default".into();

        // A directory where the sealed index belongs makes its replacement fail
        // deterministically (even with CAP_DAC_OVERRIDE); items/ stays writable.
        let index = dir.join("meta.sealed");
        let committed = std::fs::read(&index).unwrap();
        std::fs::remove_file(&index).unwrap();
        std::fs::create_dir(&index).unwrap();
        std::fs::write(index.join("occupied"), b"").unwrap();
        let res = v.upsert_items(vec![
            (existing, sample_payload("b")),
            (fresh, sample_payload("n")),
        ]);
        std::fs::remove_dir_all(&index).unwrap();
        std::fs::write(&index, committed).unwrap();
        assert!(matches!(res, Err(Error::Io(_))), "{res:?}");

        let mut reopened = Vault::open(&dir).unwrap();
        reopened.unlock(&pp()).unwrap();
        for vault in [&v, &reopened] {
            let meta = vault.meta().unwrap();
            assert_eq!(meta.items.len(), 1);
            assert_eq!(vault.read_payload(&e).unwrap(), sample_payload("a"));
        }
        assert_eq!(std::fs::read_dir(dir.join("items")).unwrap().count(), 1);
    }

    #[test]
    fn upsert_repairs_an_indexed_item_whose_record_is_missing() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let mut v = Vault::create(&dir, &[&pp()]).unwrap();
        let e = v
            .upsert_items(vec![(sample_meta(), sample_payload("a"))])
            .unwrap()[0]
            .id
            .clone();
        std::fs::remove_file(dir.join("items").join(format!("{e}.sealed"))).unwrap();
        assert!(v.read_payload(&e).is_err());

        let out = v
            .upsert_items(vec![(sample_meta(), sample_payload("b"))])
            .unwrap();
        assert_eq!(
            (out[0].id.as_str(), out[0].outcome),
            (e.as_str(), UpsertOutcome::Updated)
        );
        assert_eq!(v.read_payload(&e).unwrap(), sample_payload("b"));
        // An ordinary update stages the old record; committing removes it.
        v.upsert_items(vec![(sample_meta(), sample_payload("c"))])
            .unwrap();
        assert_eq!(v.read_payload(&e).unwrap(), sample_payload("c"));
        let names: Vec<_> = std::fs::read_dir(dir.join("items"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from(format!("{e}.sealed"))]);
    }

    #[test]
    fn restoring_an_unreplaced_record_drops_the_staged_link() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("item.sealed");
        std::fs::write(&path, b"old record").unwrap();
        // The write failed before replacing `path`: both names are one file.
        let backup = Backup::take(&path).unwrap();
        assert!(matches!(backup, Backup::Staged(_)));
        backup.restore(&path).unwrap();
        let names: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("item.sealed")]);
        assert_eq!(std::fs::read(&path).unwrap(), b"old record");
    }

    #[test]
    fn upsert_removes_records_an_interrupted_upsert_staged() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let mut v = Vault::create(&dir, &[&pp()]).unwrap();
        let stale = dir.join("items").join(".0123.sealed.abcd.prev");
        std::fs::write(&stale, b"old sealed record").unwrap();
        let id = v
            .upsert_items(vec![(sample_meta(), sample_payload("a"))])
            .unwrap()[0]
            .id
            .clone();
        assert!(!stale.exists());
        // Deleting an item also drops a record staged after the last upsert.
        std::fs::write(&stale, b"old sealed record").unwrap();
        v.delete_item(&id).unwrap();
        assert!(!stale.exists());
    }

    #[test]
    fn unlock_restores_a_staged_record_the_index_still_references() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let mut v = Vault::create(&dir, &[&pp()]).unwrap();
        let e = v
            .upsert_items(vec![(sample_meta(), sample_payload("a"))])
            .unwrap()[0]
            .id
            .clone();
        drop(v);
        // A crash after an update replaced the record but before its index
        // committed: the staged link holds the committed record.
        let items = dir.join("items");
        let record = items.join(format!("{e}.sealed"));
        std::fs::hard_link(&record, items.join(format!(".{e}.sealed.crash.prev"))).unwrap();
        write_private(&record, b"uncommitted record").unwrap();

        let mut reopened = Vault::open(&dir).unwrap();
        reopened.unlock(&pp()).unwrap();
        assert_eq!(reopened.read_payload(&e).unwrap(), sample_payload("a"));
        let names: Vec<_> = std::fs::read_dir(&items)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from(format!("{e}.sealed"))]);
    }

    #[test]
    fn unlock_keeps_a_staged_record_it_cannot_restore() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let mut v = Vault::create(&dir, &[&pp()]).unwrap();
        let e = v
            .upsert_items(vec![(sample_meta(), sample_payload("a"))])
            .unwrap()[0]
            .id
            .clone();
        drop(v);
        let items = dir.join("items");
        let record = items.join(format!("{e}.sealed"));
        let staged = items.join(format!(".{e}.sealed.crash.prev"));
        std::fs::hard_link(&record, &staged).unwrap();
        // The canonical name cannot be replaced (a non-empty directory).
        std::fs::remove_file(&record).unwrap();
        std::fs::create_dir(&record).unwrap();
        std::fs::write(record.join("occupied"), b"").unwrap();

        let mut reopened = Vault::open(&dir).unwrap();
        let err = reopened.unlock(&pp()).unwrap_err();
        assert!(err.to_string().contains("could not restore"), "{err}");
        assert!(staged.exists(), "the only committed record must survive");
        assert!(
            reopened.meta().is_err(),
            "a failed recovery leaves the vault locked"
        );

        std::fs::remove_dir_all(&record).unwrap();
        reopened.unlock(&pp()).unwrap();
        assert_eq!(reopened.read_payload(&e).unwrap(), sample_payload("a"));
        assert!(!staged.exists());
    }

    #[test]
    fn unlock_fails_when_staged_records_cannot_be_settled() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        Vault::create(&dir, &[&pp()]).unwrap();
        let items = dir.join("items");

        // A staged name that cannot be removed (a non-empty directory).
        let stuck = items.join(".0123.sealed.abcd.prev");
        std::fs::create_dir(&stuck).unwrap();
        std::fs::write(stuck.join("occupied"), b"").unwrap();
        let mut v = Vault::open(&dir).unwrap();
        let err = v.unlock(&pp()).unwrap_err();
        assert!(
            err.to_string()
                .contains("could not remove the staged record"),
            "{err}"
        );
        assert!(v.meta().is_err());
        std::fs::remove_dir_all(&stuck).unwrap();

        // An items directory that cannot be scanned.
        std::fs::rename(&items, dir.join("items.moved")).unwrap();
        std::fs::write(&items, b"not a directory").unwrap();
        assert!(matches!(v.unlock(&pp()), Err(Error::Io(_))));
        assert!(v.meta().is_err());
        std::fs::remove_file(&items).unwrap();
        std::fs::rename(dir.join("items.moved"), &items).unwrap();
        v.unlock(&pp()).unwrap();
    }

    #[test]
    fn unlock_keeps_a_staged_record_it_cannot_read() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let mut v = Vault::create(&dir, &[&pp()]).unwrap();
        let e = v
            .upsert_items(vec![(sample_meta(), sample_payload("a"))])
            .unwrap()[0]
            .id
            .clone();
        drop(v);
        let items = dir.join("items");
        let record = items.join(format!("{e}.sealed"));
        // An uncommitted record is in place, and the staged one cannot be read.
        let staged = items.join(format!(".{e}.sealed.crash.prev"));
        std::fs::create_dir(&staged).unwrap();
        std::fs::write(staged.join("occupied"), b"").unwrap();
        write_private(&record, b"uncommitted record").unwrap();

        let mut reopened = Vault::open(&dir).unwrap();
        let err = reopened.unlock(&pp()).unwrap_err();
        assert!(err.to_string().contains("could not read"), "{err}");
        assert!(
            staged.exists(),
            "an unreadable staged record must not be discarded"
        );
        assert!(reopened.meta().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn unlock_discards_an_obsolete_staged_record_without_reading_it() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let mut v = Vault::create(&dir, &[&pp()]).unwrap();
        let e = v
            .upsert_items(vec![(sample_meta(), sample_payload("a"))])
            .unwrap()[0]
            .id
            .clone();
        drop(v);
        // The update committed but the process exited before discarding the
        // staged record; that record cannot be read.
        // A dangling symlink cannot be read even with CAP_DAC_OVERRIDE, but it
        // can be removed.
        let staged = dir.join("items").join(format!(".{e}.sealed.crash.prev"));
        std::os::unix::fs::symlink(d.path().join("gone"), &staged).unwrap();

        let mut reopened = Vault::open(&dir).unwrap();
        reopened.unlock(&pp()).unwrap();
        assert_eq!(reopened.read_payload(&e).unwrap(), sample_payload("a"));
        assert!(std::fs::symlink_metadata(&staged).is_err());
    }

    #[test]
    fn upsert_items_while_recovery_blocked_preserves_pending_delivery_and_audit_head() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let mut v = Vault::create(&dir, &[&pp()]).unwrap();
        let e = v
            .upsert_items(vec![(sample_meta(), sample_payload("a"))])
            .unwrap()[0]
            .id
            .clone();
        let expected = AuditLog::prepare(
            v.audit.head(),
            delivery("expected"),
            Some(&v.keys().unwrap().audit),
        );
        v.save_with_delivery(std::slice::from_ref(&expected))
            .unwrap();
        let original_head = v.meta().unwrap().audit_head.clone();
        v.audit
            .append(delivery("other"), Some(&v.keys.as_ref().unwrap().audit))
            .unwrap();
        drop(v);

        let mut v = Vault::open(&dir).unwrap();
        v.unlock(&pp()).unwrap();
        assert!(v.recovery_blocked);
        assert_eq!(v.deferred_delivery, vec![expected.clone()]);
        assert_eq!(v.meta().unwrap().audit_head, original_head);
        assert!(!v.verify_audit().unwrap().ok());

        v.upsert_items(vec![
            (sample_meta(), sample_payload("b")),
            (
                item(ItemKind::Cookie, Some("github.com"), "_gh_sess"),
                sample_payload("n"),
            ),
        ])
        .unwrap();

        assert!(v.recovery_blocked);
        assert_eq!(v.deferred_delivery, vec![expected.clone()]);
        assert_eq!(v.meta().unwrap().audit_head, original_head);
        assert_eq!(v.audit_tail(4).unwrap().len(), 1);
        assert!(!v.verify_audit().unwrap().ok());
        let stored = v.load_meta(v.keys().unwrap()).unwrap();
        assert_eq!(stored.pending_delivery, vec![expected.clone()]);
        assert_eq!(stored.meta.audit_head, original_head);
        assert_eq!(v.meta().unwrap().items.len(), 2);
        assert_eq!(v.read_payload(&e).unwrap(), sample_payload("b"));
        drop(v);

        let mut reopened = Vault::open(&dir).unwrap();
        reopened.unlock(&pp()).unwrap();
        assert!(reopened.recovery_blocked);
        assert_eq!(reopened.deferred_delivery, vec![expected]);
        assert_eq!(reopened.meta().unwrap().audit_head, original_head);
        assert!(!reopened.verify_audit().unwrap().ok());
        assert_eq!(reopened.meta().unwrap().items.len(), 2);
        assert_eq!(reopened.read_payload(&e).unwrap(), sample_payload("b"));
        assert!(reopened.audit(delivery("another")).is_err());
    }

    #[test]
    fn upsert_items_stages_and_recovers_deferred_delivery() {
        let mut denied = delivery("denied");
        denied.kind = "vault.unlock".into();
        denied.decision = "deny".into();
        denied.item = None;

        // With the audit log writable, upsert stages and recovers the deferred entry.
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let mut v = Vault::create(&dir, &[&pp()]).unwrap();
        let e = v
            .upsert_items(vec![(sample_meta(), sample_payload("a"))])
            .unwrap()[0]
            .id
            .clone();
        let entry = AuditLog::prepare_at(
            v.audit.head(),
            delivery("last"),
            Some(&v.keys().unwrap().audit),
            42,
        );
        v.save_with_delivery(&[entry]).unwrap();
        v.lock();
        v.audit(denied.clone()).unwrap();
        drop(v);

        let mut v = Vault::open(&dir).unwrap();
        v.unlock(&pp()).unwrap();
        assert!(!v.recovery_blocked);
        assert_eq!(v.deferred_delivery.len(), 1);
        assert!(!v.verify_audit().unwrap().ok());

        v.upsert_items(vec![(sample_meta(), sample_payload("b"))])
            .unwrap();
        assert!(v.deferred_delivery.is_empty());
        assert!(!v.recovery_blocked);
        assert_eq!(v.read_payload(&e).unwrap(), sample_payload("b"));
        let entries = v.audit_tail(3).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].event, denied);
        assert_eq!(entries[1].event, delivery("last"));
        assert_eq!(entries[1].ts_ms, 42);
        let verified = v.verify_audit().unwrap();
        assert!(verified.ok());
        assert_eq!(verified.unauthenticated, 1);
        assert!(
            v.load_meta(v.keys().unwrap())
                .unwrap()
                .pending_delivery
                .is_empty()
        );

        // With the audit log temporarily unavailable, upsert still persists the
        // staged delivery plan alongside the updated item for later recovery.
        let d2 = tempfile::tempdir().unwrap();
        let dir2 = d2.path().join("kv");
        let mut v2 = Vault::create(&dir2, &[&pp()]).unwrap();
        let e2 = v2
            .upsert_items(vec![(sample_meta(), sample_payload("a"))])
            .unwrap()[0]
            .id
            .clone();
        let entry2 = AuditLog::prepare_at(
            v2.audit.head(),
            delivery("last"),
            Some(&v2.keys().unwrap().audit),
            99,
        );
        v2.save_with_delivery(&[entry2]).unwrap();
        v2.lock();
        v2.audit(denied.clone()).unwrap();
        drop(v2);

        let mut v2 = Vault::open(&dir2).unwrap();
        v2.unlock(&pp()).unwrap();
        let log = dir2.join("audit.log");
        let saved = dir2.join("saved.log");
        std::fs::rename(&log, &saved).unwrap();

        v2.upsert_items(vec![(sample_meta(), sample_payload("b"))])
            .unwrap();
        assert!(v2.recovery_blocked);
        assert_eq!(v2.deferred_delivery.len(), 1);
        assert_eq!(
            v2.load_meta(v2.keys().unwrap())
                .unwrap()
                .pending_delivery
                .len(),
            1
        );
        assert_eq!(v2.read_payload(&e2).unwrap(), sample_payload("b"));
        drop(v2);

        std::fs::rename(&saved, &log).unwrap();
        let mut reopened = Vault::open(&dir2).unwrap();
        reopened.unlock(&pp()).unwrap();
        assert_eq!(reopened.read_payload(&e2).unwrap(), sample_payload("b"));
        let entries = reopened.audit_tail(3).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].event, denied);
        assert_eq!(entries[1].event, delivery("last"));
        assert_eq!(entries[1].ts_ms, 99);
        let verified = reopened.verify_audit().unwrap();
        assert!(verified.ok());
        assert_eq!(verified.unauthenticated, 1);
    }

    #[test]
    fn unlock_settles_staged_records_before_resuming_pending_delivery() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let mut v = Vault::create(&dir, &[&pp()]).unwrap();
        let e = v
            .upsert_items(vec![(sample_meta(), sample_payload("a"))])
            .unwrap()[0]
            .id
            .clone();
        let first = AuditLog::prepare(
            v.audit.head(),
            delivery("first"),
            Some(&v.keys().unwrap().audit),
        );
        let last = AuditLog::prepare(
            &first.head(),
            delivery("last"),
            Some(&v.keys().unwrap().audit),
        );
        let expected = [first, last];
        v.save_with_delivery(&expected).unwrap();
        v.audit.append_prepared(&expected[0]).unwrap();
        drop(v);

        let items = dir.join("items");
        let record = items.join(format!("{e}.sealed"));
        let staged = items.join(format!(".{e}.sealed.crash.prev"));
        std::fs::hard_link(&record, &staged).unwrap();

        // While settling the staged record fails, unlock stays locked and does
        // not resume pending delivery.
        std::fs::remove_file(&record).unwrap();
        std::fs::create_dir(&record).unwrap();
        std::fs::write(record.join("occupied"), b"").unwrap();
        let mut reopened = Vault::open(&dir).unwrap();
        let err = reopened.unlock(&pp()).unwrap_err();
        assert!(err.to_string().contains("could not restore"), "{err}");
        assert!(!reopened.is_unlocked());
        assert_eq!(reopened.audit_tail(3).unwrap(), vec![expected[0].clone()]);

        // Once the canonical slot can be replaced, unlock restores the staged
        // record and then resumes the remaining pending delivery entry.
        std::fs::remove_dir_all(&record).unwrap();
        write_private(&record, b"uncommitted record").unwrap();
        reopened.unlock(&pp()).unwrap();
        assert_eq!(reopened.read_payload(&e).unwrap(), sample_payload("a"));
        let names: Vec<_> = std::fs::read_dir(&items)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from(format!("{e}.sealed"))]);
        assert_eq!(reopened.audit_tail(3).unwrap(), expected);
        assert!(reopened.verify_audit().unwrap().ok());
    }

    #[test]
    fn upsert_surfaces_backup_discard_error_without_rollback_or_skipping_anchor() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        use crate::rollback::GenerationAnchor;

        struct SabotageStagedOnRecord {
            items_dir: PathBuf,
            target_gen: u64,
            recorded: Arc<AtomicU64>,
            sabotaged: Arc<AtomicU64>,
        }

        impl GenerationAnchor for SabotageStagedOnRecord {
            fn last(&self, _vault_id: &str) -> Result<u64> {
                Ok(self.recorded.load(Ordering::SeqCst))
            }

            fn record(&self, _vault_id: &str, generation: u64) -> Result<()> {
                self.recorded.fetch_max(generation, Ordering::SeqCst);
                if generation == self.target_gen {
                    for entry in std::fs::read_dir(&self.items_dir)? {
                        let entry = entry?;
                        let name = entry.file_name();
                        let name = name.to_string_lossy();
                        if name.starts_with('.') && name.ends_with(".prev") {
                            let path = entry.path();
                            std::fs::remove_file(&path)?;
                            std::fs::create_dir(&path)?;
                            std::fs::write(path.join("occupied"), b"")?;
                            self.sabotaged.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                }
                Ok(())
            }
        }

        let d = tempfile::tempdir().unwrap();
        Backup::Absent.discard().unwrap();
        Backup::Staged(d.path().join("missing.prev"))
            .discard()
            .unwrap();

        let dir = d.path().join("kv");
        let items = dir.join("items");
        let mut v = Vault::create(&dir, &[&pp()]).unwrap();
        let big_item = |byte: u8| {
            let bytes = vec![byte; crate::record::INLINE_FILE_LIMIT + 1];
            crate::record::file_record("Default/History", 0o600, &bytes)
                .unwrap()
                .into_item("chrome", "Chrome", "Default", "full")
        };
        let existing = sample_meta();
        let initial = v
            .upsert_items(vec![(existing.clone(), sample_payload("a")), big_item(1)])
            .unwrap();
        let e = initial[0].id.clone();
        let big_id = initial[1].id.clone();
        let old_hash = v.meta().unwrap().items[&big_id]
            .blob
            .clone()
            .expect("big file stored as blob");
        let old_blob = dir.join("blobs").join(format!("{old_hash}.sealed"));
        assert!(old_blob.exists());
        let target_gen = v.meta().unwrap().generation + 1;
        let recorded = Arc::new(AtomicU64::new(0));
        let sabotaged = Arc::new(AtomicU64::new(0));
        let mut v = v
            .with_anchor(Box::new(SabotageStagedOnRecord {
                items_dir: items.clone(),
                target_gen,
                recorded: Arc::clone(&recorded),
                sabotaged: Arc::clone(&sabotaged),
            }))
            .unwrap();

        let err = v
            .upsert_items(vec![
                (existing, sample_payload("b")),
                big_item(2),
                (
                    item(ItemKind::Cookie, Some("github.com"), "_gh_sess"),
                    sample_payload("n"),
                ),
            ])
            .unwrap_err();
        assert!(matches!(err, Error::Corrupt(_)), "{err:?}");
        assert!(
            err.to_string()
                .contains("could not remove the staged record"),
            "{err}"
        );
        assert_eq!(sabotaged.load(Ordering::SeqCst), 2);
        assert_eq!(recorded.load(Ordering::SeqCst), target_gen);
        assert_eq!(v.meta().unwrap().generation, target_gen);
        assert_eq!(v.meta().unwrap().items.len(), 3);
        assert_eq!(v.read_payload(&e).unwrap(), sample_payload("b"));
        let new_hash = v.meta().unwrap().items[&big_id]
            .blob
            .clone()
            .expect("replacement big file stored as blob");
        assert_ne!(new_hash, old_hash);
        assert!(
            !old_blob.exists(),
            "replaced blob should be garbage-collected even when discard fails"
        );
        assert!(
            dir.join("blobs")
                .join(format!("{new_hash}.sealed"))
                .exists()
        );
        assert_eq!(
            &v.read_blob(&new_hash).unwrap()[..],
            &vec![2u8; crate::record::INLINE_FILE_LIMIT + 1][..]
        );
        for id in v.meta().unwrap().items.keys() {
            v.read_payload(id).unwrap();
        }
        drop(v);

        let mut removed = 0;
        for entry in std::fs::read_dir(&items).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') && name.ends_with(".prev") {
                std::fs::remove_dir_all(entry.path()).unwrap();
                removed += 1;
            }
        }
        assert_eq!(removed, 2);

        let mut reopened = Vault::open(&dir).unwrap();
        reopened.unlock(&pp()).unwrap();
        assert_eq!(reopened.meta().unwrap().items.len(), 3);
        assert_eq!(reopened.read_payload(&e).unwrap(), sample_payload("b"));
        assert_eq!(
            &reopened.read_blob(&new_hash).unwrap()[..],
            &vec![2u8; crate::record::INLINE_FILE_LIMIT + 1][..]
        );
        for id in reopened.meta().unwrap().items.keys() {
            reopened.read_payload(id).unwrap();
        }
    }

    #[test]
    fn protectors_can_be_added_and_removed_but_not_the_last() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        let mut v = Vault::create(&dir, &[&pp()]).unwrap();
        let only = v.header().protectors[0].id.clone();
        assert!(v.remove_protector(&only).is_err());
        let rk = RecoveryKey::generate().unwrap();
        let rec = v.add_protector(&RecoveryProtector(rk.clone())).unwrap();
        v.remove_protector(&only).unwrap();
        let mut v = Vault::open(&dir).unwrap();
        assert!(v.unlock(&pp()).is_err());
        v.unlock(&RecoveryProtector(rk)).unwrap();
        assert_eq!(v.header().protectors[0].id, rec.id);
    }

    fn item(kind: ItemKind, domain: Option<&str>, key: &str) -> ItemMeta {
        ItemMeta {
            kind,
            domain: domain.map(str::to_string),
            key: key.into(),
            ..sample_meta()
        }
    }

    fn vault(d: &tempfile::TempDir) -> Vault {
        Vault::create(&d.path().join("kv"), &[&pp()]).unwrap()
    }

    #[test]
    fn keys_are_per_app_and_per_type() {
        let d = tempfile::tempdir().unwrap();
        let mut v = vault(&d);
        let mut slack_cookie = item(ItemKind::Cookie, Some("github.com"), "user_session");
        slack_cookie.provider_id = "slack".into();
        let out = v
            .upsert_items(vec![
                (
                    item(ItemKind::Cookie, Some("github.com"), "user_session"),
                    sample_payload("1"),
                ),
                // Same domain and key in another app: a different item.
                (slack_cookie, sample_payload("2")),
                // Same domain and key, another type: a different item.
                (
                    item(ItemKind::LocalStorage, Some("github.com"), "user_session"),
                    sample_payload("3"),
                ),
                // Domains compare case-insensitively.
                (
                    item(ItemKind::Cookie, Some("GitHub.com"), "user_session"),
                    sample_payload("4"),
                ),
            ])
            .unwrap();
        assert_eq!(v.meta().unwrap().items.len(), 3);
        assert_eq!(out.len(), 3, "one result per distinct key");
        assert_eq!(v.read_payload(&out[0].id).unwrap(), sample_payload("4"));
    }

    fn exported(entry: &str, rows: serde_json::Value) -> Vec<(ItemMeta, ItemPayload)> {
        let entry = crate::model::PayloadEntry {
            rel_path: entry.into(),
            mode: 0o600,
            data: crypto::b64_encode(rows.to_string().as_bytes()),
        };
        crate::record::codec_for("chrome")
            .export(vec![entry], &Default::default())
            .unwrap()
            .records
            .into_iter()
            .map(|r| r.into_item("chrome", "Google Chrome", "Default", "full"))
            .collect()
    }

    /// One partitioned cookie: Chrome keeps one per `ancestor` and allows both.
    fn partitioned(ancestor: i64, value: &str) -> serde_json::Value {
        serde_json::json!({
            "host_key": ".example.com", "name": "sid", "path": "/",
            "value": crypto::b64_encode(value.as_bytes()), "expires_utc": 0,
            "is_secure": true, "is_httponly": true, "samesite": 0,
            "partition_key": "https://top.example", "has_cross_site_ancestor": ancestor
        })
    }

    /// Saves `rows`, two records the browser keeps apart, twice.
    fn assert_kept_apart(entry: &str, rows: serde_json::Value) {
        let d = tempfile::tempdir().unwrap();
        let mut v = vault(&d);
        let items = exported(entry, rows);
        let records: Vec<ItemPayload> = items.iter().map(|(_, p)| p.clone()).collect();
        let saved = v.upsert_items(items.clone()).unwrap();
        assert_eq!(saved.len(), 2, "{entry}: a value was lost");
        for (u, record) in saved.iter().zip(&records) {
            assert!(v.read_payload(&u.id).unwrap() == *record, "{entry}");
        }
        // Saving the app again finds the same two.
        let again = v.upsert_items(items).unwrap();
        assert!(again.iter().all(|u| u.outcome == UpsertOutcome::Unchanged));
        assert_eq!(v.meta().unwrap().items.len(), 2);
    }

    #[test]
    fn partitioned_cookies_the_browser_keeps_apart_are_not_merged() {
        assert_kept_apart(
            crate::record::COOKIES_ENTRY,
            serde_json::json!([partitioned(1, "cross"), partitioned(0, "same")]),
        );
    }

    /// Two keys that are no text (a lone surrogate each) and read the same.
    #[test]
    fn storage_keys_that_only_read_the_same_are_not_merged() {
        assert_kept_apart(
            crate::record::LOCAL_STORAGE_ENTRY,
            serde_json::json!([
                {"origin": "https://a.example", "key": "\u{fffd}", "key_raw": "ANg=", "value": "one"},
                {"origin": "https://a.example", "key": "\u{fffd}", "key_raw": "Adg=", "value": "two"}
            ]),
        );
    }

    /// An item saved before its key told these records apart is updated, with
    /// the user's choices kept, not left behind as a stale second copy.
    #[test]
    fn an_item_saved_under_an_earlier_key_is_updated_in_place() {
        for reversed in [false, true] {
            let d = tempfile::tempdir().unwrap();
            let mut v = vault(&d);
            let cookies = |rows: &[serde_json::Value]| {
                exported(crate::record::COOKIES_ENTRY, serde_json::json!(rows))
            };
            let mut old = cookies(&[partitioned(0, "old")]);
            old[0].0.key = "sid (partitioned: https://top.example)".into();
            old[0].0.policy.unattended = true;
            let id = v.upsert_items(old).unwrap()[0].id.clone();

            let mut rows = vec![partitioned(0, "new"), partitioned(1, "cross")];
            if reversed {
                rows.reverse();
            }
            let items = cookies(&rows);
            let same_site = cookies(&[partitioned(0, "new")]).remove(0);
            v.upsert_items(items).unwrap();
            let meta = v.meta().unwrap().clone();
            assert_eq!(meta.items.len(), 2);
            let it = &meta.items[&id];
            assert_eq!(it.key, same_site.0.key);
            assert!(it.policy.unattended);
            assert!(v.read_payload(&id).unwrap() == same_site.1);
        }
    }

    #[test]
    fn delete_items_is_one_write_and_crypto_shreds() {
        let d = tempfile::tempdir().unwrap();
        let mut v = vault(&d);
        let ids: Vec<String> = v
            .upsert_items(vec![
                (
                    item(ItemKind::Cookie, Some("a.test"), "a"),
                    sample_payload("a"),
                ),
                (
                    item(ItemKind::Cookie, Some("b.test"), "b"),
                    sample_payload("b"),
                ),
                (item(ItemKind::File, None, "x/y"), sample_payload("c")),
            ])
            .unwrap()
            .into_iter()
            .map(|u| u.id)
            .collect();
        let before = v.meta().unwrap().generation;
        let removed = v
            .delete_items(&[ids[0].clone(), ids[1].clone(), ids[0].clone()])
            .unwrap();
        assert_eq!(removed.len(), 2);
        assert_eq!(v.meta().unwrap().generation, before + 1);
        assert_eq!(v.meta().unwrap().items.len(), 1);
        for id in &ids[..2] {
            assert!(
                !d.path()
                    .join("kv/items")
                    .join(format!("{id}.sealed"))
                    .exists()
            );
        }
        // An unknown id deletes nothing.
        assert!(v.delete_items(&[ids[2].clone(), "nope".into()]).is_err());
        assert_eq!(v.meta().unwrap().items.len(), 1);
    }

    /// A delete whose index was written but whose sync failed (or that died
    /// there) reports an error, and trying again says "not found". The sealed
    /// records must still go.
    #[test]
    fn unlock_shreds_what_an_interrupted_delete_left() {
        let d = tempfile::tempdir().unwrap();
        let mut v = vault(&d);
        let big = vec![7u8; crate::record::INLINE_FILE_LIMIT + 1];
        let big = crate::record::file_record("Default/History", 0o600, &big)
            .unwrap()
            .into_item("chrome", "Chrome", "Default", "full");
        let ids: Vec<String> = v
            .upsert_items(vec![
                (
                    item(ItemKind::Cookie, Some("a.test"), "a"),
                    sample_payload("a"),
                ),
                big,
                (
                    item(ItemKind::Cookie, Some("b.test"), "b"),
                    sample_payload("b"),
                ),
            ])
            .unwrap()
            .into_iter()
            .map(|u| u.id)
            .collect();
        let sealed = |id: &str| d.path().join("kv/items").join(format!("{id}.sealed"));
        let blobs = || {
            std::fs::read_dir(d.path().join("kv/blobs"))
                .unwrap()
                .count()
        };
        assert_eq!(blobs(), 1);

        io_trace::fail_sync(true);
        let r = v.delete_items(&ids[..2]);
        io_trace::fail_sync(false);
        assert!(matches!(r, Err(Error::Io(_))), "{r:?}");
        assert!(matches!(v.delete_items(&ids[..2]), Err(Error::NotFound(_))));

        v.lock();
        v.unlock(&pp()).unwrap();
        for id in &ids[..2] {
            assert!(!sealed(id).exists(), "a deleted item's record outlived it");
        }
        assert_eq!(blobs(), 0, "a deleted file's bytes outlived it");
        assert_eq!(v.read_payload(&ids[2]).unwrap(), sample_payload("b"));
    }

    /// A crash between writing a sealed file and renaming it into place leaves
    /// the whole file, with its wrapped key, under a temporary name.
    #[test]
    fn unlock_and_delete_shred_what_an_interrupted_write_left() {
        let d = tempfile::tempdir().unwrap();
        let mut v = vault(&d);
        let id = v.put_item(sample_meta(), &sample_payload("a")).unwrap();
        v.put_blob(b"kept only while an item names it").unwrap();
        let root = d.path().join("kv");
        let sealed = std::fs::read(v.item_path(&id).unwrap()).unwrap();
        let left = [
            root.join(format!("items/.{id}.sealed.{}.tmp", "ab".repeat(16))),
            root.join(format!("blobs/.{}.sealed.x.tmp", "0".repeat(64))),
            root.join(".meta.sealed.x.tmp"),
            root.join(".vault.json.x.tmp"),
        ];
        let leave = || {
            for path in &left {
                std::fs::write(path, &sealed).unwrap();
            }
        };
        let gone = |when: &str| {
            for path in &left {
                assert!(!path.exists(), "{} outlived {when}", path.display());
            }
        };
        leave();
        v.lock();
        v.unlock(&pp()).unwrap();
        gone("an unlock");
        assert_eq!(v.read_payload(&id).unwrap(), sample_payload("a"));

        leave();
        v.delete_item(&id).unwrap();
        gone("a delete");
        assert!(v.verify_audit().unwrap().ok());
    }

    #[test]
    fn a_format_1_vault_is_reported_not_misread() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("kv");
        drop(Vault::create(&dir, &[&pp()]).unwrap());
        let mut header: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("vault.json")).unwrap()).unwrap();
        header["format"] = 1.into();
        std::fs::write(dir.join("vault.json"), serde_json::to_vec(&header).unwrap()).unwrap();
        assert!(matches!(Vault::open(&dir), Err(Error::OldFormat(1))));
    }

    #[test]
    fn big_files_become_content_addressed_blobs_and_come_back_inline() {
        use base64::Engine as _;
        let d = tempfile::tempdir().unwrap();
        let mut v = vault(&d);
        let big = vec![7u8; crate::record::INLINE_FILE_LIMIT + 1];
        let rec = |path: &str, bytes: &[u8]| {
            let n = crate::record::file_record(path, 0o600, bytes).unwrap();
            let (m, p) = n.into_item("chrome", "Chrome", "Default", "full");
            (m, p)
        };
        let out = v
            .upsert_items(vec![
                rec("Default/History", &big),
                rec("Default/History.copy", &big),
                rec("Default/Bookmarks", b"{}"),
            ])
            .unwrap();
        let meta = v.meta().unwrap().items.clone();
        let hash = meta[&out[0].id].blob.clone().expect("a big file is a blob");
        assert_eq!(
            meta[&out[1].id].blob.as_ref(),
            Some(&hash),
            "same bytes, one blob"
        );
        assert!(meta[&out[2].id].blob.is_none(), "a small file stays inline");
        assert_eq!(
            std::fs::read_dir(d.path().join("kv/blobs"))
                .unwrap()
                .count(),
            1
        );

        // The record never carries the bytes.
        let p = v.read_payload(&out[0].id).unwrap();
        assert!(
            !p.record.contains("content") && p.record.contains(&hash),
            "{}",
            p.record
        );
        let inlined = v.inline_blobs(&p).unwrap();
        let f: crate::record::FileRecord = serde_json::from_str(&inlined.record).unwrap();
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(f.content.clone().unwrap())
                .unwrap(),
            big
        );
        assert_eq!(&v.read_blob(&hash).unwrap()[..], &big[..]);

        // No plaintext, and a swapped blob is refused.
        let blob = d.path().join("kv/blobs").join(format!("{hash}.sealed"));
        let on_disk = std::fs::read(&blob).unwrap();
        assert!(!String::from_utf8_lossy(&on_disk).contains("BwcHBwcH"));
        std::fs::write(&blob, b"{}").unwrap();
        assert!(v.read_blob(&hash).is_err());
        // Saving the file again repairs a damaged blob.
        v.upsert_items(vec![rec("Default/History", &big)]).unwrap();
        assert_eq!(&v.read_blob(&hash).unwrap()[..], &big[..]);

        // Deleting one holder keeps the blob; deleting the last shreds it.
        v.delete_items(&[out[0].id.clone()]).unwrap();
        assert!(blob.exists());
        v.delete_items(&[out[1].id.clone()]).unwrap();
        assert!(!blob.exists(), "no item names it any more");
        // Saving the same big file again is "unchanged".
        let again = v
            .upsert_items(vec![rec("Default/Bookmarks", b"{}")])
            .unwrap();
        assert_eq!(again[0].outcome, UpsertOutcome::Unchanged);
    }

    fn two_items(v: &mut Vault) -> Vec<String> {
        v.upsert_items(vec![
            (
                item(ItemKind::Cookie, Some("a.example"), "s"),
                sample_payload("1"),
            ),
            (
                item(ItemKind::Cookie, Some("b.example"), "s"),
                sample_payload("2"),
            ),
        ])
        .unwrap()
        .into_iter()
        .map(|u| u.id)
        .collect()
    }

    #[cfg(unix)]
    #[test]
    fn deleting_never_writes_through_a_link() {
        let d = tempfile::tempdir().unwrap();
        let mut v = vault(&d);
        let ids = two_items(&mut v);
        let victim = d.path().join("victim");
        std::fs::write(&victim, b"precious").unwrap();
        let record = v.item_path(&ids[0]).unwrap();
        std::fs::remove_file(&record).unwrap();
        std::os::unix::fs::symlink(&victim, &record).unwrap();
        v.delete_items(&ids[..1]).unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"precious");
        assert!(std::fs::symlink_metadata(&record).is_err());
    }

    #[test]
    fn one_record_that_cannot_be_removed_does_not_keep_the_others() {
        let d = tempfile::tempdir().unwrap();
        let mut v = vault(&d);
        let ids = two_items(&mut v);
        // A directory in its place cannot be unlinked as a file.
        let stuck = v.item_path(&ids[0]).unwrap();
        std::fs::remove_file(&stuck).unwrap();
        std::fs::create_dir(&stuck).unwrap();
        assert!(v.delete_items(&ids).is_err());
        assert!(!v.item_path(&ids[1]).unwrap().exists());
    }

    #[cfg(unix)]
    #[test]
    fn linked_and_oversized_files_are_not_read() {
        let d = tempfile::tempdir().unwrap();
        drop(vault(&d));
        let dir = d.path().join("kv");
        let path = dir.join("vault.json");
        let mut header = std::fs::read(&path).unwrap();
        let moved = d.path().join("moved.json");
        std::fs::rename(&path, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &path).unwrap();
        assert!(Vault::open(&dir).is_err());
        std::fs::remove_file(&path).unwrap();
        header.resize(MAX_PLAIN_FILE_BYTES as usize + 1, b' ');
        std::fs::write(&path, &header).unwrap();
        assert!(Vault::open(&dir).is_err());
    }

    #[test]
    fn a_new_vault_exists_only_once_its_index_does() {
        let d = tempfile::tempdir().unwrap();
        io_trace::take();
        drop(vault(&d));
        let steps = io_trace::take();
        let at = |s: &str| steps.iter().position(|x| x == s);
        let header = at("rename vault.json").unwrap();
        assert!(at("sync meta.sealed").unwrap() < header, "{steps:?}");
        assert!(header < at("sync vault.json").unwrap(), "{steps:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_protector_change_that_was_not_written_did_not_happen() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let mut v = vault(&d);
        let rk = || RecoveryProtector(RecoveryKey::generate().unwrap());
        let first = v.header().protectors[0].id.clone();
        v.add_protector(&rk()).unwrap();
        let mode = |m| {
            let p = std::fs::Permissions::from_mode(m);
            std::fs::set_permissions(d.path().join("kv"), p).unwrap();
        };
        mode(0o500);
        let added = v.add_protector(&rk());
        let removed = v.remove_protector(&first);
        mode(0o700);
        assert!(added.is_err() && removed.is_err());
        assert_eq!(v.header().protectors.len(), 2);
        assert_eq!(v.header().protectors[0].id, first);
    }
}
