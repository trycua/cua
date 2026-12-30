// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The local backend: a versioned object store in a directory
//! (`$CUA_HOME/volume/data` by default).
//!
//! ```text
//! <root>/heads/<a>.d/<b>.d/<c>.o          the current version's metadata (JSON)
//! <root>/versions/<a>.d/<b>.d/<c>.o/<v>   every version's bytes (<v>.del: a delete)
//! <root>/.lock                            one writer at a time (all processes)
//! ```
//!
//! Every path component gets a suffix (`.d` for folders, `.o` for objects),
//! so `a` and `a/b` can both exist, as they can in S3. Version ids sort by
//! time. The etag is the content's SHA-256.
//!
//! Keys and version ids also arrive from other machines and from agents, so
//! both are checked before they become a path, and the path is checked to be
//! inside the store ([`FsBackend::contained`]).

use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};

use crate::backend::{Backend, Condition, ObjectMeta, VersionInfo};
use crate::path::{check_components, check_portable};
use crate::{Error, Result, now_ms, sha256_hex};

/// A file being written beside the one it becomes, gone again unless
/// [`Temp::place`] puts it there.
pub(crate) struct Temp(pub(crate) PathBuf);

impl Temp {
    fn beside(path: &Path) -> Result<Temp> {
        cua_home::guard_write(path)?;
        let dir = path
            .parent()
            .ok_or_else(|| Error::Invalid("no parent".into()))?;
        fs::create_dir_all(dir)?;
        Ok(Temp(dir.join(format!(".tmp-{}", crate::new_id()))))
    }

    /// Syncs a file written by path.
    fn sync(&self) -> Result<()> {
        // Opened for writing: Windows refuses FlushFileBuffers on a
        // read-only handle (Access is denied).
        Ok(OpenOptions::new().write(true).open(&self.0)?.sync_all()?)
    }

    fn place(self, path: &Path) -> Result<()> {
        fs::rename(&self.0, path)?;
        self.keep();
        Ok(())
    }

    /// Leaves the file where it is.
    pub(crate) fn keep(mut self) -> PathBuf {
        std::mem::take(&mut self.0)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.0);
        }
    }
}

/// Refuses `bytes` that are not what `meta` says they are.
pub(crate) fn check_content(meta: &ObjectMeta, bytes: &[u8]) -> Result<()> {
    if bytes.len() as u64 == meta.size && sha256_hex(bytes) == meta.etag {
        return Ok(());
    }
    Err(Error::Backend(format!(
        "{} version {} arrived damaged",
        meta.key, meta.version
    )))
}

/// A directory-backed, versioned object store.
#[derive(Clone, Debug)]
pub struct FsBackend {
    root: PathBuf,
    /// The store existed at some point in this process (it was there when
    /// opened, or a write created it). A store that was there and is gone
    /// was removed on purpose (its home was deleted): a later write must
    /// not bring the whole directory chain back.
    seen: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl FsBackend {
    /// A store rooted at `root` (created on first write).
    pub fn new(root: impl Into<PathBuf>) -> FsBackend {
        let root = root.into();
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(root.is_dir()));
        FsBackend { root, seen }
    }

    /// Refuses (as `NotFound`) when the store was there and was removed;
    /// otherwise the store directory exists afterwards.
    fn ensure_root(&self) -> Result<()> {
        use std::sync::atomic::Ordering::SeqCst;
        // `seen` is read before the directory check: a clone creating the
        // store at the same moment sets it only after the directory exists,
        // so a missing directory with `seen` already set was removed.
        let seen = self.seen.load(SeqCst);
        if self.root.is_dir() {
            self.seen.store(true, SeqCst);
            return Ok(());
        }
        if seen {
            return Err(Error::NotFound(format!(
                "the store {} was removed",
                self.root.display()
            )));
        }
        cua_home::guard_write(&self.root)?;
        crate::create_private_dir(&self.root)?;
        self.seen.store(true, SeqCst);
        Ok(())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn encode(key: &str) -> Result<PathBuf> {
        let key = key.trim_end_matches('/');
        if key.is_empty() {
            return Err(Error::Invalid("empty key".into()));
        }
        check_components(key, cfg!(windows))?;
        let parts: Vec<&str> = key.split('/').collect();
        let mut p = PathBuf::new();
        for (i, c) in parts.iter().enumerate() {
            let suffix = if i + 1 == parts.len() { "o" } else { "d" };
            p.push(format!("{c}.{suffix}"));
        }
        Ok(p)
    }

    /// The directory of heads directly in `folder`.
    fn folder_dir(&self, folder: &str) -> Result<PathBuf> {
        let mut p = PathBuf::from("heads");
        for c in folder.split('/').filter(|c| !c.is_empty()) {
            check_components(c, cfg!(windows))?;
            p.push(format!("{c}.d"));
        }
        self.contained(&p)
    }

    /// `rel` under the store's root, once it is sure to stay there: `rel`
    /// has only plain names in it, and what is on disk along the way does
    /// not lead out through a link.
    fn contained(&self, rel: &Path) -> Result<PathBuf> {
        let outside = || Error::Invalid(format!("{} is not inside the store", rel.display()));
        if !rel.components().all(|c| matches!(c, Component::Normal(_))) {
            return Err(outside());
        }
        let path = self.root.join(rel);
        let is_link = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.is_symlink());
        if is_link(&path) {
            return Err(outside());
        }
        let root = match self.root.canonicalize() {
            Ok(root) => root,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(path),
            Err(e) => return Err(e.into()),
        };
        // The nearest folder that exists speaks for those still to be made.
        for dir in path.ancestors().skip(1) {
            match dir.canonicalize() {
                Ok(real) if real.starts_with(&root) => break,
                Ok(_) => return Err(outside()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if is_link(dir) {
                        return Err(outside());
                    }
                }
                Err(e) => return Err(e.into()),
            }
            if dir == self.root {
                break;
            }
        }
        Ok(path)
    }

    fn head_path(&self, key: &str) -> Result<PathBuf> {
        self.contained(&Path::new("heads").join(Self::encode(key)?))
    }

    fn versions_dir(&self, key: &str) -> Result<PathBuf> {
        self.contained(&Path::new("versions").join(Self::encode(key)?))
    }

    /// The file `name` among the versions of `key`.
    fn version_entry(&self, key: &str, name: &str) -> Result<PathBuf> {
        self.contained(&Path::new("versions").join(Self::encode(key)?).join(name))
    }

    fn version_path(&self, key: &str, version: &str) -> Result<PathBuf> {
        check_version(version)?;
        self.version_entry(key, version)
    }

    /// The delete marker `version` of `key`.
    fn marker_path(&self, key: &str, version: &str) -> Result<PathBuf> {
        check_version(version)?;
        self.version_entry(key, &format!("{version}.del"))
    }

    fn lock(&self) -> Result<File> {
        self.ensure_root()?;
        let path = self.root.join(".lock");
        cua_home::guard_write(&path)?;
        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        f.lock()?;
        Ok(f)
    }

    /// Reads one head metadata file. Returns `Ok(None)` when the file is
    /// missing (including when a concurrent delete removes it after a
    /// directory scan); all other I/O and JSON errors are returned so callers
    /// do not mistake unreadable or corrupt entries for absent ones.
    fn read_head_file(path: &Path) -> Result<Option<ObjectMeta>> {
        match fs::read(path) {
            Ok(b) => Ok(Some(serde_json::from_slice(&b)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn read_head(&self, key: &str) -> Result<Option<ObjectMeta>> {
        Self::read_head_file(&self.head_path(key)?)
    }

    fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
        Self::atomic_write_with(path, bytes, true)
    }

    /// `full`: a full barrier per file (`sync_all`, which is F_FULLFSYNC on
    /// macOS). A batch passes false: each file still reaches the device
    /// (`fsync`), and the batch ends with one full barrier.
    fn atomic_write_with(path: &Path, bytes: &[u8], full: bool) -> Result<()> {
        let tmp = Temp::beside(path)?;
        {
            let mut f = File::create(&tmp.0)?;
            f.write_all(bytes)?;
            if full {
                f.sync_all()?;
            } else {
                device_sync(&f)?;
            }
        }
        tmp.place(path)
    }

    /// A fresh version id (time-ordered, unique).
    pub fn new_version() -> String {
        // Strictly increasing within the process: two writes in the same
        // millisecond must still sort in write order, so the random suffix
        // only keeps ids apart across processes.
        static LAST_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let now = now_ms();
        let ms = LAST_MS
            .fetch_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |last| Some(now.max(last + 1)),
            )
            .map_or(now, |last| now.max(last + 1));
        format!("{:013}-{:08x}", ms, rand::random::<u32>())
    }

    fn check(cond: &Condition, current: Option<&ObjectMeta>, key: &str) -> Result<()> {
        match (cond, current) {
            (Condition::None, _) => Ok(()),
            (Condition::IfNoneMatch, None) => Ok(()),
            (Condition::IfNoneMatch, Some(_)) => {
                Err(Error::Precondition(format!("{key} already exists")))
            }
            (Condition::IfMatch(want), Some(m)) if &m.etag == want => Ok(()),
            (Condition::IfMatch(_), Some(_)) => Err(Error::Precondition(format!(
                "{key} changed since it was read"
            ))),
            (Condition::IfMatch(_), None) => Err(Error::Precondition(format!("{key} is gone"))),
        }
    }

    /// Whether a write may give `key` content: a name nothing has yet must
    /// be one every machine sharing the volume can hold.
    fn check_name(key: &str, current: Option<&ObjectMeta>) -> Result<()> {
        match current {
            Some(_) => Ok(()),
            None => check_portable(key),
        }
    }

    fn put_blocking(&self, key: &str, bytes: Vec<u8>, cond: Condition) -> Result<ObjectMeta> {
        let _lock = self.lock()?;
        let current = self.read_head(key)?;
        Self::check_name(key, current.as_ref())?;
        Self::check(&cond, current.as_ref(), key)?;
        self.put_locked(key, &bytes)
    }

    /// One unconditional write, the store lock already held.
    fn put_locked(&self, key: &str, bytes: &[u8]) -> Result<ObjectMeta> {
        self.put_locked_with(key, bytes, true)
    }

    fn put_locked_with(&self, key: &str, bytes: &[u8], full: bool) -> Result<ObjectMeta> {
        let version = Self::new_version();
        let meta = ObjectMeta {
            key: key.to_string(),
            size: bytes.len() as u64,
            etag: sha256_hex(bytes),
            version: version.clone(),
            modified_ms: now_ms(),
        };
        Self::atomic_write_with(&self.version_path(key, &version)?, bytes, full)?;
        Self::atomic_write_with(&self.head_path(key)?, &serde_json::to_vec(&meta)?, full)?;
        if key.starts_with(crate::feed::DEVICES_PREFIX) {
            self.drop_older_versions(key, &version);
        }
        Ok(meta)
    }

    /// A device's presence record (`.cua-devices/<id>.json`) is a heartbeat
    /// written every 30 seconds with only `last_seen_ms` changed: its
    /// history is no use to anyone and grew by thousands of files a day, so
    /// only the newest version is kept. A failed removal is not an error;
    /// the next write tries again.
    fn drop_older_versions(&self, key: &str, keep: &str) {
        let Ok(dir) = self.versions_dir(key) else {
            return;
        };
        let Ok(entries) = fs::read_dir(&dir) else {
            return;
        };
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy() != keep {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    /// Runs `f` over `items` on a few threads; the results keep their order.
    fn on_threads<T: Sync, R: Send>(
        items: &[T],
        f: impl Fn(&T) -> Result<R> + Sync,
    ) -> Result<Vec<R>> {
        const THREADS: usize = 8;
        let chunk = items.len().div_ceil(THREADS).max(1);
        let f = &f;
        let results: Vec<Result<Vec<R>>> = std::thread::scope(|s| {
            let handles: Vec<_> = items
                .chunks(chunk)
                .map(|part| s.spawn(move || part.iter().map(f).collect::<Result<Vec<_>>>()))
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(Error::Backend("drive writer panicked".into())))
                })
                .collect()
        });
        let mut out = Vec::with_capacity(items.len());
        for r in results {
            out.extend(r?);
        }
        Ok(out)
    }

    /// The full disk barrier that ends a batch (store lock held).
    fn batch_barrier(&self) -> Result<()> {
        // Opened for writing: Windows refuses FlushFileBuffers on a
        // read-only handle (Access is denied).
        OpenOptions::new()
            .write(true)
            .open(self.root.join(".lock"))?
            .sync_all()?;
        Ok(())
    }

    /// Many unconditional writes under one lock, on a few threads (each file
    /// is still written, synced and renamed into place on its own).
    fn put_many_blocking(&self, items: Vec<(String, Vec<u8>)>) -> Result<Vec<ObjectMeta>> {
        let _lock = self.lock()?;
        for (key, _) in &items {
            if check_portable(key).is_err() {
                Self::check_name(key, self.read_head(key)?.as_ref())?;
            }
        }
        let out = Self::on_threads(&items, |(k, b)| self.put_locked_with(k, b, false))?;
        if !out.is_empty() {
            self.batch_barrier()?;
        }
        Ok(out)
    }

    fn delete_blocking(&self, key: &str, cond: Condition) -> Result<String> {
        let _lock = self.lock()?;
        let current = self.read_head(key)?;
        if current.is_none() && cond == Condition::None {
            return Err(Error::NotFound(key.to_string()));
        }
        Self::check(&cond, current.as_ref(), key)?;
        let version = Self::new_version();
        Self::atomic_write(&self.marker_path(key, &version)?, b"")?;
        let head = self.head_path(key)?;
        cua_home::guard_write(&head)?;
        fs::remove_file(head)?;
        Ok(version)
    }

    fn get_blocking(&self, key: &str, version: Option<&str>) -> Result<(Vec<u8>, ObjectMeta)> {
        match version {
            None => {
                let head = self.read_head(key)?;
                let meta = head.ok_or_else(|| Error::NotFound(key.to_string()))?;
                let bytes = fs::read(self.version_path(key, &meta.version)?)?;
                Ok((bytes, meta))
            }
            Some(v) => {
                let path = self.version_path(key, v)?;
                let bytes = fs::read(&path).map_err(|e| match e.kind() {
                    std::io::ErrorKind::NotFound => Error::NotFound(format!("{key} version {v}")),
                    _ => e.into(),
                })?;
                let modified_ms = version_ms(v);
                Ok((
                    bytes.clone(),
                    ObjectMeta {
                        key: key.to_string(),
                        size: bytes.len() as u64,
                        etag: sha256_hex(&bytes),
                        version: v.to_string(),
                        modified_ms,
                    },
                ))
            }
        }
    }

    fn list_blocking(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        let (folder, _) = match prefix.rfind('/') {
            Some(i) => prefix.split_at(i + 1),
            None => ("", prefix),
        };
        let start = self.folder_dir(folder)?;
        let mut out = vec![];
        let mut stack = vec![(start, folder.to_string())];
        // Bounded by the tree on disk; each directory is visited once.
        while let Some((dir, key_prefix)) = stack.pop() {
            let rd = match fs::read_dir(&dir) {
                Ok(rd) => rd,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            for entry in rd {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if let Some(d) = name.strip_suffix(".d") {
                    stack.push((entry.path(), format!("{key_prefix}{d}/")));
                } else if let Some(o) = name.strip_suffix(".o") {
                    let key = format!("{key_prefix}{o}");
                    if key.starts_with(prefix)
                        && let Some(m) = Self::read_head_file(&entry.path())?
                    {
                        out.push(m);
                    }
                }
            }
        }
        out.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(out)
    }

    fn versions_blocking(&self, key: &str) -> Result<Vec<VersionInfo>> {
        let dir = self.versions_dir(key)?;
        let head = self.read_head(key)?;
        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::NotFound(key.to_string()));
            }
            Err(e) => return Err(e.into()),
        };
        let mut out = vec![];
        for entry in rd {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let (version, deleted) = match name.strip_suffix(".del") {
                Some(v) => (v.to_string(), true),
                None => (name.clone(), false),
            };
            // A write in progress, or not a file of the store's.
            if check_version(&version).is_err() {
                continue;
            }
            let size = if deleted { 0 } else { entry.metadata()?.len() };
            out.push(VersionInfo {
                latest: !deleted && head.as_ref().is_some_and(|h| h.version == version),
                modified_ms: version_ms(&version),
                version,
                size,
                deleted,
            });
        }
        out.sort_by(|a, b| b.version.cmp(&a.version));
        Ok(out)
    }
}

impl FsBackend {
    fn get_range_blocking(
        &self,
        key: &str,
        version: &str,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>> {
        let path = self.version_path(key, version)?;
        let f = File::open(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => Error::NotFound(format!("{key} version {version}")),
            _ => e.into(),
        })?;
        let size = f.metadata()?.len();
        if offset >= size {
            return Ok(vec![]);
        }
        let want = len.min(size - offset) as usize;
        let mut buf = vec![0u8; want];
        let mut done = 0;
        while done < want {
            let n = read_at(&f, &mut buf[done..], offset + done as u64)?;
            if n == 0 {
                break;
            }
            done += n;
        }
        buf.truncate(done);
        Ok(buf)
    }

    /// Copies `src` into the store as a new version of `key`, hashing on the
    /// way; the store lock is held only for the precondition and the rename.
    fn put_file_blocking(&self, key: &str, src: &Path, cond: Condition) -> Result<ObjectMeta> {
        use sha2::Digest as _;
        use std::io::Read as _;
        self.ensure_root()?;
        let version = Self::new_version();
        let tmp = Temp::beside(&self.version_path(key, &version)?)?;
        let mut input = File::open(src)?;
        let mut out = File::create(&tmp.0)?;
        let mut hasher = sha2::Sha256::new();
        let mut buf = vec![0u8; 1 << 20];
        let mut size = 0u64;
        loop {
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            out.write_all(&buf[..n])?;
            size += n as u64;
        }
        out.sync_all()?;
        drop(out);
        let etag = hex::encode(hasher.finalize());
        let _lock = self.lock()?;
        let current = self.read_head(key)?;
        Self::check_name(key, current.as_ref())?;
        Self::check(&cond, current.as_ref(), key)?;
        // Versions sort in the order they became current.
        let version = Self::new_version();
        tmp.place(&self.version_path(key, &version)?)?;
        let meta = ObjectMeta {
            key: key.to_string(),
            size,
            etag,
            version,
            modified_ms: now_ms(),
        };
        Self::atomic_write(&self.head_path(key)?, &serde_json::to_vec(&meta)?)?;
        Ok(meta)
    }

    /// `to` may keep a name from before names had to be portable: moving a
    /// Space's folder copies what is in it. [`crate::Session`] checks the
    /// names its callers choose.
    fn copy_blocking(&self, src: &ObjectMeta, to: &str, cond: Condition) -> Result<ObjectMeta> {
        let _lock = self.lock()?;
        Self::check(&cond, self.read_head(to)?.as_ref(), to)?;
        let version = Self::new_version();
        let dst = self.version_path(to, &version)?;
        let tmp = Temp::beside(&dst)?;
        // A clone on APFS; a copy elsewhere.
        let size = fs::copy(self.version_path(&src.key, &src.version)?, &tmp.0)?;
        if size != src.size {
            return Err(Error::Backend(format!(
                "{} version {} is damaged: {size} of {} bytes",
                src.key, src.version, src.size
            )));
        }
        tmp.sync()?;
        tmp.place(&dst)?;
        let meta = ObjectMeta {
            key: to.to_string(),
            size: src.size,
            etag: src.etag.clone(),
            version,
            modified_ms: now_ms(),
        };
        Self::atomic_write(&self.head_path(to)?, &serde_json::to_vec(&meta)?)?;
        Ok(meta)
    }

    fn has_object(dir: &Path) -> Result<bool> {
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            let rd = match fs::read_dir(&d) {
                Ok(rd) => rd,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            for e in rd {
                let e = e?;
                let name = e.file_name();
                let name = name.to_string_lossy();
                if name.ends_with(".o") {
                    return Ok(true);
                }
                if name.ends_with(".d") {
                    stack.push(e.path());
                }
            }
        }
        Ok(false)
    }

    fn list_dir_blocking(&self, folder: &str) -> Result<(Vec<ObjectMeta>, Vec<String>)> {
        let dir = self.folder_dir(folder)?;
        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((vec![], vec![])),
            Err(e) => return Err(e.into()),
        };
        let mut files = vec![];
        let mut folders = vec![];
        for entry in rd {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(d) = name.strip_suffix(".d") {
                if Self::has_object(&entry.path())? {
                    folders.push(format!("{folder}{d}/"));
                }
            } else if name.ends_with(".o")
                && let Some(m) = Self::read_head_file(&entry.path())?
            {
                files.push(m);
            }
        }
        files.sort_by(|a, b| a.key.cmp(&b.key));
        folders.sort();
        Ok((files, folders))
    }
}

/// Where the bytes of an applied version come from.
pub enum ApplySource {
    /// In memory.
    Bytes(Vec<u8>),
    /// A finished file the store takes: moved (same file system) or copied.
    /// With `link` the file stays where it is and the store gets a hard link
    /// (a copy where hard links are not possible).
    File { path: PathBuf, link: bool },
}

/// What replication needs from the local store: writes that keep the
/// owner's version ids (so history, etags and preconditions mean the same
/// on every machine), heads moved back to an earlier version, and the paths
/// of version files. None of this changes the [`Backend`] contract.
impl FsBackend {
    /// Deletes `key` like [`Backend::delete`] and returns the delete marker's
    /// version id (what replication ships).
    pub async fn delete_versioned(&self, key: &str, cond: Condition) -> Result<String> {
        let (me, key) = (self.clone(), key.to_string());
        blocking(move || me.delete_blocking(&key, cond)).await
    }

    /// The file holding `version` of `key`.
    pub fn version_file(&self, key: &str, version: &str) -> Result<PathBuf> {
        self.version_path(key, version)
    }

    fn install_version(&self, meta: &ObjectMeta, src: ApplySource, full: bool) -> Result<()> {
        let dst = self.version_path(&meta.key, &meta.version)?;
        if dst.is_file() {
            // Already there (a replayed record).
            if let ApplySource::File { path, link: false } = src {
                let _ = fs::remove_file(path);
            }
            return Ok(());
        }
        self.ensure_root()?;
        match src {
            ApplySource::Bytes(b) => {
                check_content(meta, &b)?;
                Self::atomic_write_with(&dst, &b, full)
            }
            ApplySource::File { path, link } => {
                let tmp = Temp::beside(&dst)?;
                if link {
                    if fs::hard_link(&path, &tmp.0).is_err() {
                        fs::copy(&path, &tmp.0)?;
                    }
                } else if fs::rename(&path, &tmp.0).is_err() {
                    fs::copy(&path, &tmp.0)?;
                    let _ = fs::remove_file(&path);
                }
                tmp.sync()?;
                tmp.place(&dst)
            }
        }
    }

    /// Makes `meta` (a version the owner assigned) the head of its key,
    /// storing its bytes under that version. Idempotent.
    pub async fn apply_put(&self, meta: ObjectMeta, src: ApplySource) -> Result<ObjectMeta> {
        let me = self.clone();
        blocking(move || {
            let _lock = me.lock()?;
            me.install_version(&meta, src, true)?;
            Self::atomic_write(&me.head_path(&meta.key)?, &serde_json::to_vec(&meta)?)?;
            Ok(meta)
        })
        .await
    }

    /// [`FsBackend::apply_put`] for many small objects at once: one lock, a
    /// few threads, one disk barrier at the end (each file is still written,
    /// synced and renamed whole, so a crash leaves each either old or new).
    /// `items` are in log order; a key that comes up twice ends at its last.
    pub async fn apply_many(&self, items: Vec<(ObjectMeta, Vec<u8>)>) -> Result<()> {
        let me = self.clone();
        blocking(move || {
            if items.is_empty() {
                return Ok(());
            }
            let _lock = me.lock()?;
            // Every version first, then the heads that point at them.
            Self::on_threads(&items, |(meta, bytes)| {
                me.install_version(meta, ApplySource::Bytes(bytes.clone()), false)
            })?;
            let last: std::collections::BTreeMap<&str, &ObjectMeta> =
                items.iter().map(|(m, _)| (m.key.as_str(), m)).collect();
            let heads: Vec<&ObjectMeta> = last.into_values().collect();
            Self::on_threads(&heads, |meta| {
                Self::atomic_write_with(
                    &me.head_path(&meta.key)?,
                    &serde_json::to_vec(meta)?,
                    false,
                )
            })?;
            me.batch_barrier()
        })
        .await
    }

    /// The heads of `keys`, in order.
    pub async fn heads(&self, keys: Vec<String>) -> Result<Vec<Option<ObjectMeta>>> {
        let me = self.clone();
        blocking(move || keys.iter().map(|k| me.read_head(k)).collect()).await
    }

    /// Records the owner's delete marker `version` and removes the head.
    /// Idempotent.
    pub async fn apply_delete(&self, key: &str, version: &str) -> Result<()> {
        let (me, key, version) = (self.clone(), key.to_string(), version.to_string());
        blocking(move || {
            let _lock = me.lock()?;
            let marker = me.marker_path(&key, &version)?;
            if !marker.is_file() {
                Self::atomic_write(&marker, b"")?;
            }
            let head = me.head_path(&key)?;
            match fs::remove_file(head) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e.into()),
            }
        })
        .await
    }

    /// Moves the head of `key` to `to` (a version this store still holds;
    /// `None`: no head). Versions are never removed, so nothing is lost.
    pub async fn set_head(&self, key: &str, to: Option<ObjectMeta>) -> Result<()> {
        let (me, key) = (self.clone(), key.to_string());
        blocking(move || {
            let _lock = me.lock()?;
            let head = me.head_path(&key)?;
            match to {
                Some(m) => {
                    if !me.version_path(&key, &m.version)?.is_file() {
                        return Err(Error::NotFound(format!("{key} version {}", m.version)));
                    }
                    Self::atomic_write(&head, &serde_json::to_vec(&m)?)
                }
                None => match fs::remove_file(head) {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(e.into()),
                },
            }
        })
        .await
    }

    /// Removes one version's bytes (a finished spool entry; never used on
    /// the data store).
    pub async fn purge_version(&self, key: &str, version: &str) -> Result<()> {
        let (me, key, version) = (self.clone(), key.to_string(), version.to_string());
        blocking(move || {
            let p = me.version_path(&key, &version)?;
            match fs::remove_file(&p) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            if let Ok(Some(h)) = me.read_head(&key)
                && h.version == version
            {
                let _ = fs::remove_file(me.head_path(&key)?);
            }
            Ok(())
        })
        .await
    }

    /// Free bytes on the file system holding the store (best effort).
    pub fn free_bytes(&self) -> Option<u64> {
        #[cfg(unix)]
        {
            let probe = if self.root.exists() {
                self.root.clone()
            } else {
                self.root.parent()?.to_path_buf()
            };
            let c = std::ffi::CString::new(probe.to_string_lossy().as_bytes()).ok()?;
            // SAFETY: an all-zero statvfs is a valid value to pass as an out pointer.
            let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
            // SAFETY: `c` is a valid C string and `st` a valid out pointer.
            if unsafe { libc::statvfs(c.as_ptr(), &mut st) } == 0 {
                return Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64));
            }
            None
        }
        #[cfg(not(unix))]
        {
            None
        }
    }
}

#[cfg(unix)]
fn read_at(f: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(f, buf, offset)
}

#[cfg(windows)]
fn read_at(f: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(f, buf, offset)
}

/// Pushes a file's data to the device without a full cache barrier.
#[cfg(unix)]
fn device_sync(f: &File) -> Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: a valid open descriptor for the duration of the call.
    if unsafe { libc::fsync(f.as_raw_fd()) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error().into())
    }
}

#[cfg(not(unix))]
fn device_sync(f: &File) -> Result<()> {
    Ok(f.sync_data()?)
}

/// Whether `v` has the form [`FsBackend::new_version`] gives: 13 digits, a
/// `-` and 8 lowercase hex digits.
fn check_version(v: &str) -> Result<()> {
    let ok = v.split_once('-').is_some_and(|(ms, id)| {
        ms.len() == 13
            && ms.bytes().all(|b| b.is_ascii_digit())
            && id.len() == 8
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    });
    if ok {
        Ok(())
    } else {
        Err(Error::Invalid(format!("version {v:?}")))
    }
}

fn version_ms(v: &str) -> u64 {
    v.split('-')
        .next()
        .and_then(|t| t.parse().ok())
        .unwrap_or(0)
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Error::Backend(format!("drive task: {e}")))?
}

#[async_trait::async_trait]
impl Backend for FsBackend {
    fn kind(&self) -> &'static str {
        "fs"
    }

    async fn put(&self, key: &str, bytes: Vec<u8>, cond: Condition) -> Result<ObjectMeta> {
        let (me, key) = (self.clone(), key.to_string());
        blocking(move || me.put_blocking(&key, bytes, cond)).await
    }

    async fn get(&self, key: &str, version: Option<&str>) -> Result<(Vec<u8>, ObjectMeta)> {
        let (me, key, v) = (self.clone(), key.to_string(), version.map(str::to_string));
        blocking(move || me.get_blocking(&key, v.as_deref())).await
    }

    async fn head(&self, key: &str) -> Result<Option<ObjectMeta>> {
        let (me, key) = (self.clone(), key.to_string());
        blocking(move || me.read_head(&key)).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        let (me, prefix) = (self.clone(), prefix.to_string());
        blocking(move || me.list_blocking(&prefix)).await
    }

    async fn delete(&self, key: &str, cond: Condition) -> Result<()> {
        self.delete_versioned(key, cond).await.map(|_| ())
    }

    async fn versions(&self, key: &str) -> Result<Vec<VersionInfo>> {
        let (me, key) = (self.clone(), key.to_string());
        blocking(move || me.versions_blocking(&key)).await
    }

    async fn put_many(&self, items: Vec<(String, Vec<u8>)>) -> Result<Vec<ObjectMeta>> {
        let me = self.clone();
        blocking(move || me.put_many_blocking(items)).await
    }

    async fn get_range(&self, key: &str, version: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        let (me, key, v) = (self.clone(), key.to_string(), version.to_string());
        blocking(move || me.get_range_blocking(&key, &v, offset, len)).await
    }

    async fn put_file(&self, key: &str, file: &Path, cond: Condition) -> Result<ObjectMeta> {
        let (me, key, file) = (self.clone(), key.to_string(), file.to_path_buf());
        blocking(move || me.put_file_blocking(&key, &file, cond)).await
    }

    async fn list_dir(&self, folder: &str) -> Result<(Vec<ObjectMeta>, Vec<String>)> {
        let (me, folder) = (self.clone(), folder.to_string());
        blocking(move || me.list_dir_blocking(&folder)).await
    }

    async fn copy_version(
        &self,
        src: &ObjectMeta,
        to: &str,
        cond: Condition,
    ) -> Result<ObjectMeta> {
        let (me, src, to) = (self.clone(), src.clone(), to.to_string());
        blocking(move || me.copy_blocking(&src, &to, cond)).await
    }

    fn identity(&self) -> String {
        format!("fs:{}", self.root.display())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every file under `dir`.
    fn files_in(dir: &Path) -> Vec<PathBuf> {
        let mut out = vec![];
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(d).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    out.push(p);
                }
            }
        }
        out
    }

    /// Bytes that are not the version they came as (a peer's bad disk or
    /// memory) are refused: the file stays as it was.
    #[tokio::test]
    async fn a_version_that_arrives_damaged_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let b = FsBackend::new(dir.path().join("data"));
        b.put("k", b"old".to_vec(), Condition::None).await.unwrap();
        let meta = ObjectMeta {
            key: "k".into(),
            size: 3,
            etag: sha256_hex(b"new"),
            version: FsBackend::new_version(),
            modified_ms: 0,
        };
        for bad in [&b"nex"[..], b"ne", b""] {
            let one = b.apply_put(meta.clone(), ApplySource::Bytes(bad.to_vec()));
            assert_eq!(one.await.unwrap_err().tag(), "backend");
            let many = b.apply_many(vec![(meta.clone(), bad.to_vec())]).await;
            assert_eq!(many.unwrap_err().tag(), "backend");
            assert_eq!(b.get("k", None).await.unwrap().0, b"old");
        }
        b.apply_many(vec![(meta, b"new".to_vec())]).await.unwrap();
        assert_eq!(b.get("k", None).await.unwrap().0, b"new");
    }

    /// A copy never gives a damaged version a good one's name, and leaves
    /// nothing behind.
    #[tokio::test]
    async fn a_damaged_version_is_not_copied() {
        let dir = tempfile::tempdir().unwrap();
        let b = FsBackend::new(dir.path().join("data"));
        let m = b.put("k", b"whole".to_vec(), Condition::None).await;
        let file = b.version_file("k", &m.unwrap().version).unwrap();
        fs::write(&file, b"who").unwrap();
        let before = files_in(dir.path()).len();
        assert_eq!(b.copy("k", "copy").await.unwrap_err().tag(), "backend");
        assert!(b.head("copy").await.unwrap().is_none());
        assert_eq!(files_in(dir.path()).len(), before);
    }

    /// A write that fails half way (a full disk, say) leaves nothing.
    #[tokio::test]
    async fn a_failed_write_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let b = FsBackend::new(dir.path().join("data"));
        b.put("k", b"v".to_vec(), Condition::None).await.unwrap();
        // The lock cannot be taken.
        let lock = dir.path().join("data/.lock");
        fs::remove_file(&lock).unwrap();
        fs::create_dir(&lock).unwrap();
        let src = dir.path().join("src");
        fs::write(&src, b"new").unwrap();
        let before = files_in(dir.path()).len();
        assert!(b.put_file("k", &src, Condition::None).await.is_err());
        assert_eq!(files_in(dir.path()).len(), before);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_new_store_is_its_owners_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let home = tempfile::tempdir().unwrap();
        let d = crate::Drive::open_local(home.path());
        let user = d.session(crate::Context::user());
        user.write("public/a", b"a".to_vec(), Condition::None)
            .await
            .unwrap();
        let mode = fs::metadata(d.state_dir()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    /// The heartbeat a device writes every 30 s keeps no history, while any
    /// other key keeps all of its versions.
    #[tokio::test]
    async fn a_presence_record_keeps_only_its_newest_version() {
        let dir = tempfile::tempdir().unwrap();
        let b = FsBackend::new(dir.path().join("data"));
        let key = format!("{}d1.json", crate::feed::DEVICES_PREFIX);
        for i in 0..5 {
            b.put(
                &key,
                format!("{{\"last_seen_ms\":{i}}}").into_bytes(),
                Condition::None,
            )
            .await
            .unwrap();
        }
        let versions = b.versions(&key).await.unwrap();
        assert_eq!(versions.len(), 1, "{versions:?}");
        let (body, meta) = b.get(&key, None).await.unwrap();
        assert_eq!(body, b"{\"last_seen_ms\":4}");
        assert_eq!(meta.version, versions[0].version);
        for i in 0..3 {
            b.put("notes.txt", vec![i], Condition::None).await.unwrap();
        }
        assert_eq!(b.versions("notes.txt").await.unwrap().len(), 3);
    }

    /// A store whose home was deleted stays deleted: a device heartbeat
    /// (a write every 30 s) must not bring the directory chain back, and a
    /// store that never existed is still created on its first write.
    #[tokio::test]
    async fn a_removed_store_is_not_brought_back_by_a_later_write() {
        let home = tempfile::tempdir().unwrap();
        let root = home
            .path()
            .join("env")
            .join("home")
            .join("volume")
            .join("data");
        let b = FsBackend::new(&root);
        // First write on a store that never existed creates it.
        b.put(".cua-devices/d1.json", b"{}".to_vec(), Condition::None)
            .await
            .unwrap();
        assert!(root.is_dir());
        // Its home is torn down.
        std::fs::remove_dir_all(home.path().join("env")).unwrap();
        for _ in 0..2 {
            let e = b
                .put(".cua-devices/d1.json", b"{}".to_vec(), Condition::None)
                .await
                .unwrap_err();
            assert_eq!(e.tag(), "not_found", "{e}");
        }
        assert!(
            !home.path().join("env").exists(),
            "nothing was recreated, not even a lock file"
        );
        // A clone shares the knowledge; a store opened on the path later
        // starts fresh (a home that is set up again is a new home).
        assert!(
            b.clone()
                .put("k", b"v".to_vec(), Condition::None)
                .await
                .is_err()
        );
        assert!(!home.path().join("env").exists());
        FsBackend::new(&root)
            .put("k", b"v".to_vec(), Condition::None)
            .await
            .unwrap();
        assert!(root.is_dir());
    }

    /// Concurrent first writes on a store that does not exist yet all land:
    /// one clone creating the store must not make another, which looked
    /// before the store was there, take it for removed.
    #[test]
    fn concurrent_first_writes_all_create_the_store() {
        for _ in 0..2000 {
            let home = tempfile::tempdir().unwrap();
            let b = FsBackend::new(home.path().join("data"));
            let start = std::sync::Arc::new(std::sync::Barrier::new(16));
            let threads: Vec<_> = (0..16)
                .map(|_| {
                    let (b, start) = (b.clone(), start.clone());
                    std::thread::spawn(move || {
                        start.wait();
                        b.ensure_root()
                    })
                })
                .collect();
            for t in threads {
                t.join().unwrap().unwrap();
            }
        }
    }

    /// A run of log records may hold several versions of one key: all are
    /// kept, and the head is the last one, however the threads interleave.
    #[tokio::test]
    async fn a_batch_applied_with_a_key_twice_ends_at_its_last_version() {
        let dir = tempfile::tempdir().unwrap();
        let b = FsBackend::new(dir.path().join("data"));
        let items: Vec<(ObjectMeta, Vec<u8>)> = (0..64)
            .map(|i| {
                let bytes = format!("{i}").into_bytes();
                let meta = ObjectMeta {
                    key: format!("k{}", i % 2),
                    size: bytes.len() as u64,
                    etag: sha256_hex(&bytes),
                    version: FsBackend::new_version(),
                    modified_ms: 0,
                };
                (meta, bytes)
            })
            .collect();
        b.apply_many(items.clone()).await.unwrap();
        for (key, last) in [("k0", 62), ("k1", 63)] {
            let (bytes, meta) = b.get(key, None).await.unwrap();
            assert_eq!((&meta, &bytes), (&items[last].0, &items[last].1));
            assert_eq!(b.versions(key).await.unwrap().len(), 32);
        }
    }

    #[tokio::test]
    async fn versions_preconditions_and_s3_shaped_keys() {
        let dir = tempfile::tempdir().unwrap();
        let b = FsBackend::new(dir.path());
        let m1 = b
            .put("a/b.txt", b"one".to_vec(), Condition::IfNoneMatch)
            .await
            .unwrap();
        assert_eq!(
            b.put("a/b.txt", b"x".to_vec(), Condition::IfNoneMatch)
                .await
                .unwrap_err()
                .tag(),
            "precondition_failed"
        );
        let m2 = b
            .put(
                "a/b.txt",
                b"two".to_vec(),
                Condition::IfMatch(m1.etag.clone()),
            )
            .await
            .unwrap();
        assert_eq!(
            b.put(
                "a/b.txt",
                b"3".to_vec(),
                Condition::IfMatch(m1.etag.clone())
            )
            .await
            .unwrap_err()
            .tag(),
            "precondition_failed"
        );
        // A key and a folder of the same name coexist.
        b.put("a", b"file a".to_vec(), Condition::None)
            .await
            .unwrap();
        assert_eq!(b.get("a", None).await.unwrap().0, b"file a");
        assert_eq!(b.get("a/b.txt", None).await.unwrap().0, b"two");
        assert_eq!(b.get("a/b.txt", Some(&m1.version)).await.unwrap().0, b"one");
        let keys: Vec<String> = b
            .list("")
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.key)
            .collect();
        assert_eq!(keys, ["a", "a/b.txt"]);
        let keys: Vec<String> = b
            .list("a/")
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.key)
            .collect();
        assert_eq!(keys, ["a/b.txt"]);
        b.delete("a/b.txt", Condition::None).await.unwrap();
        assert!(b.head("a/b.txt").await.unwrap().is_none());
        let hist = b.versions("a/b.txt").await.unwrap();
        assert_eq!(hist.len(), 3);
        assert!(hist[0].deleted);
        assert_eq!(hist[1].version, m2.version);
        assert!(!hist.iter().any(|h| h.latest));
        // Restore is a put of an old version.
        let (old, _) = b.get("a/b.txt", Some(&m1.version)).await.unwrap();
        b.put("a/b.txt", old, Condition::IfNoneMatch).await.unwrap();
        assert_eq!(b.get("a/b.txt", None).await.unwrap().0, b"one");
        assert_eq!(
            b.delete("missing", Condition::None)
                .await
                .unwrap_err()
                .tag(),
            "not_found"
        );
        assert!(b.get("a/b.txt", Some("../../x")).await.is_err());
    }

    /// Version ids come from agents (`volume_read`, `volume_restore`) and
    /// from other machines: only the store's own form reaches the disk.
    #[tokio::test]
    async fn a_version_id_is_never_a_path() {
        let dir = tempfile::tempdir().unwrap();
        let b = FsBackend::new(dir.path().join("data"));
        let m = b.put("k", b"v".to_vec(), Condition::None).await.unwrap();
        for _ in 0..1000 {
            check_version(&FsBackend::new_version()).unwrap();
        }
        let upper = m.version.to_uppercase() + "A";
        let marker = format!("{}.del", m.version);
        let stream = format!("{}:x", m.version);
        let padded = format!("{} ", m.version);
        for bad in [
            "",
            ".",
            "..",
            ".tmp-1",
            "../../x",
            "\\Users\\me\\.ssh\\id_ed25519",
            "C:\\Users\\me\\.ssh\\id_ed25519",
            "C:x",
            "\\\\host\\share\\x",
            "\\\\?\\C:\\x",
            "/etc/passwd",
            "0000000000001-0000000\0",
            "0000000000001-0000000G",
            "0000000000001-0000000A",
            "0000000000001",
            "1-00000000",
            &upper,
            &marker,
            &stream,
            &padded,
        ] {
            let meta = ObjectMeta {
                version: bad.to_string(),
                ..m.clone()
            };
            let refused = [
                b.get("k", Some(bad)).await.err(),
                b.get_range("k", bad, 0, 1).await.err(),
                b.version_file("k", bad).err(),
                b.copy_version(&meta, "k2", Condition::None).await.err(),
                b.apply_put(meta.clone(), ApplySource::Bytes(vec![]))
                    .await
                    .err(),
                b.apply_many(vec![(meta.clone(), vec![])]).await.err(),
                b.apply_delete("k", bad).await.err(),
                b.set_head("k", Some(meta)).await.err(),
                b.purge_version("k", bad).await.err(),
            ];
            for (i, e) in refused.into_iter().enumerate() {
                assert_eq!(e.expect(bad).tag(), "invalid_argument", "{i} {bad:?}");
            }
        }
        // A head that was tampered with does not lead anywhere either.
        let head = b.head_path("k").unwrap();
        let forged = ObjectMeta {
            version: "../../../secret".into(),
            ..m.clone()
        };
        fs::write(dir.path().join("secret"), b"s").unwrap();
        fs::write(&head, serde_json::to_vec(&forged).unwrap()).unwrap();
        assert_eq!(
            b.get("k", None).await.unwrap_err().tag(),
            "invalid_argument"
        );
        assert_eq!(b.get("k", Some(&m.version)).await.unwrap().0, b"v");
    }

    #[tokio::test]
    async fn new_names_are_portable_and_old_ones_stay_within_reach() {
        let dir = tempfile::tempdir().unwrap();
        let b = FsBackend::new(dir.path().join("data"));
        let file = dir.path().join("f");
        fs::write(&file, b"x").unwrap();
        for bad in ["C:x", "a/b:c", "a/nul.txt", "a\\b", "a/\0", "../x", "a//b"] {
            let refused = [
                b.put(bad, vec![], Condition::None).await.err(),
                b.put_file(bad, &file, Condition::None).await.err(),
                b.put_many(vec![("ok".into(), vec![]), (bad.into(), vec![])])
                    .await
                    .err(),
            ];
            for e in refused {
                assert_eq!(e.expect(bad).tag(), "invalid_argument", "{bad:?}");
            }
        }
        for bad in ["a\\b/", "../", "a/\0/"] {
            assert!(b.list(bad).await.is_err(), "{bad:?}");
            assert!(b.list_dir(bad).await.is_err(), "{bad:?}");
        }
        assert!(b.list("").await.unwrap().is_empty());
        // A file named before names had to be portable.
        let old = "a/12:30.md";
        let meta = ObjectMeta {
            key: old.into(),
            size: 1,
            etag: sha256_hex(b"1"),
            version: FsBackend::new_version(),
            modified_ms: 0,
        };
        let applied = b.apply_put(meta, ApplySource::Bytes(b"1".to_vec())).await;
        if cfg!(windows) {
            assert_eq!(applied.unwrap_err().tag(), "invalid_argument");
            return;
        }
        applied.unwrap();
        b.put(old, b"2".to_vec(), Condition::None).await.unwrap();
        assert_eq!(b.get(old, None).await.unwrap().0, b"2");
        b.copy_new(old, "a/12.30.md").await.unwrap();
        b.delete(old, Condition::None).await.unwrap();
        assert_eq!(b.list("a/").await.unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_does_not_lead_out_of_the_store() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        // The store itself may be reached through a link.
        fs::create_dir(dir.path().join("real")).unwrap();
        symlink(dir.path().join("real"), dir.path().join("data")).unwrap();
        let b = FsBackend::new(dir.path().join("data"));
        let m = b.put("a/k", b"v".to_vec(), Condition::None).await.unwrap();
        assert_eq!(b.get("a/k", None).await.unwrap().0, b"v");

        let out = dir.path().join("out");
        fs::create_dir_all(out.join("k.o")).unwrap();
        fs::write(out.join("k.o").join(&m.version), b"host").unwrap();
        for tree in ["heads", "versions"] {
            symlink(&out, dir.path().join("real").join(tree).join("out.d")).unwrap();
            symlink(
                dir.path().join("gone"),
                dir.path().join("real").join(tree).join("gone.d"),
            )
            .unwrap();
        }
        for key in ["out/k", "gone/k"] {
            let refused = [
                b.get(key, Some(&m.version)).await.err(),
                b.put(key, vec![], Condition::None).await.err(),
                b.list_dir(&key[..key.len() - 1]).await.err(),
            ];
            for e in refused {
                assert_eq!(e.expect(key).tag(), "invalid_argument", "{key}");
            }
        }
        // A version that is itself a link.
        let version = FsBackend::new_version();
        let leaf = dir.path().join("real/versions/a.d/k.o").join(&version);
        symlink(out.join("k.o").join(&m.version), leaf).unwrap();
        assert_eq!(
            b.get("a/k", Some(&version)).await.unwrap_err().tag(),
            "invalid_argument"
        );
    }

    #[tokio::test]
    async fn concurrent_creates_have_one_winner() {
        let dir = tempfile::tempdir().unwrap();
        let b = FsBackend::new(dir.path());
        let mut tasks = vec![];
        for i in 0..8 {
            let b = b.clone();
            tasks.push(tokio::spawn(async move {
                b.put("lease", format!("{i}").into_bytes(), Condition::IfNoneMatch)
                    .await
            }));
        }
        let mut ok = 0;
        for t in tasks {
            if t.await.unwrap().is_ok() {
                ok += 1;
            }
        }
        assert_eq!(ok, 1);
    }

    #[cfg(unix)]
    struct RestoreMode(PathBuf, u32);

    #[cfg(unix)]
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(self.1));
        }
    }

    #[tokio::test]
    async fn list_and_list_dir_surface_io_and_corrupt_head_errors() {
        let dir = tempfile::tempdir().unwrap();
        let b = FsBackend::new(dir.path());
        b.put("ok/a.txt", b"hello".to_vec(), Condition::None)
            .await
            .unwrap();
        b.put("other.txt", b"world".to_vec(), Condition::None)
            .await
            .unwrap();

        // Corrupt JSON in a head file is surfaced by both list and list_dir,
        // while an unrelated prefix that does not inspect it still succeeds.
        let bad_json = dir.path().join("heads/ok.d/bad.txt.o");
        fs::write(&bad_json, b"{not json").unwrap();
        let err = b.list("ok/").await.unwrap_err();
        assert_eq!(err.tag(), "backend", "{err}");
        let err = b.list_dir("ok/").await.unwrap_err();
        assert_eq!(err.tag(), "backend", "{err}");
        let other: Vec<String> = b
            .list("other")
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.key)
            .collect();
        assert_eq!(other, ["other.txt"]);
        fs::remove_file(&bad_json).unwrap();

        // A directory where a `.o` head file belongs causes a non-NotFound
        // read error on every platform (including when running as root).
        let dir_as_obj = dir.path().join("heads/ok.d/dir.o");
        fs::create_dir(&dir_as_obj).unwrap();
        let err = b.list("ok/").await.unwrap_err();
        assert_ne!(err.tag(), "not_found", "{err}");
        let err = b.list_dir("ok/").await.unwrap_err();
        assert_ne!(err.tag(), "not_found", "{err}");
        fs::remove_dir(&dir_as_obj).unwrap();

        // A regular file where a `.d` folder belongs surfaces from has_object
        // inside list_dir instead of silently hiding the folder.
        let file_as_dir = dir.path().join("heads/onlybad.d");
        fs::write(&file_as_dir, b"x").unwrap();
        let err = b.list_dir("").await.unwrap_err();
        assert_ne!(err.tag(), "not_found", "{err}");
        fs::remove_file(&file_as_dir).unwrap();

        let nested_bad = dir.path().join("heads/nest.d/sub.d");
        fs::create_dir_all(nested_bad.parent().unwrap()).unwrap();
        fs::write(&nested_bad, b"x").unwrap();
        let err = b.list_dir("").await.unwrap_err();
        assert_ne!(err.tag(), "not_found", "{err}");
        fs::remove_file(&nested_bad).unwrap();
        fs::remove_dir(nested_bad.parent().unwrap()).unwrap();

        #[cfg(unix)]
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            use std::os::unix::fs::PermissionsExt as _;

            let unreadable = dir.path().join("heads/ok.d/secret.o");
            fs::write(&unreadable, b"{}").unwrap();
            let _guard = RestoreMode(unreadable.clone(), 0o644);
            fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
            assert_eq!(b.list("ok/").await.unwrap_err().tag(), "forbidden");
            assert_eq!(b.list_dir("ok/").await.unwrap_err().tag(), "forbidden");
            drop(_guard);
            fs::remove_file(&unreadable).unwrap();

            b.put("locked/sub/f.txt", b"v".to_vec(), Condition::None)
                .await
                .unwrap();
            let locked_sub = dir.path().join("heads/locked.d/sub.d");
            let _dir_guard = RestoreMode(locked_sub.clone(), 0o755);
            fs::set_permissions(&locked_sub, fs::Permissions::from_mode(0o000)).unwrap();
            assert_eq!(b.list("").await.unwrap_err().tag(), "forbidden");
            assert_eq!(b.list_dir("").await.unwrap_err().tag(), "forbidden");
        }
    }

    #[tokio::test]
    async fn read_head_file_and_list_skip_missing_entries() {
        let dir = tempfile::tempdir().unwrap();
        let b = FsBackend::new(dir.path());
        b.put("keep.txt", b"stay".to_vec(), Condition::None)
            .await
            .unwrap();

        // Missing entries returned between read_dir and open/read are skipped.
        assert_eq!(
            FsBackend::read_head_file(&dir.path().join("heads/gone.o")).unwrap(),
            None
        );
        assert!(!FsBackend::has_object(&dir.path().join("heads/gone.d")).unwrap());
        assert!(b.list("missing/").await.unwrap().is_empty());
        assert_eq!(b.list_dir("missing/").await.unwrap(), (vec![], vec![]));

        // On Windows NTFS, concurrent delete plus read can hit delete-pending ERROR_ACCESS_DENIED.
        #[cfg(unix)]
        {
            let writer = b.clone();
            let churn = tokio::spawn(async move {
                for _ in 0..100 {
                    writer
                        .put("churn.txt", b"tmp".to_vec(), Condition::None)
                        .await
                        .unwrap();
                    writer.delete("churn.txt", Condition::None).await.unwrap();
                }
            });
            while !churn.is_finished() {
                let keys: Vec<String> = b
                    .list("")
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|m| m.key)
                    .collect();
                assert!(keys.iter().any(|k| k == "keep.txt"), "{keys:?}");
            }
            churn.await.unwrap();
        }
    }

    #[tokio::test]
    async fn get_version_surfaces_non_not_found_io_errors() {
        let dir = tempfile::tempdir().unwrap();
        let b = FsBackend::new(dir.path());
        let meta = b
            .put("v.txt", b"data".to_vec(), Condition::None)
            .await
            .unwrap();
        assert_eq!(
            b.get("v.txt", Some(&meta.version)).await.unwrap().0,
            b"data"
        );

        assert_eq!(
            b.get("v.txt", Some("0000000000001-00000000"))
                .await
                .unwrap_err()
                .tag(),
            "not_found"
        );
        assert_eq!(
            b.get("v.txt", Some("")).await.unwrap_err().tag(),
            "invalid_argument"
        );
        assert_eq!(
            b.get("v.txt", Some(".tmp-1")).await.unwrap_err().tag(),
            "invalid_argument"
        );

        let dir_ver = dir.path().join("versions/v.txt.o/0000000000001-deadbeef");
        fs::create_dir(&dir_ver).unwrap();
        let err = b
            .get("v.txt", Some("0000000000001-deadbeef"))
            .await
            .unwrap_err();
        assert_ne!(err.tag(), "not_found", "{err}");

        #[cfg(unix)]
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            use std::os::unix::fs::PermissionsExt as _;

            let ver_path = b.version_file("v.txt", &meta.version).unwrap();
            let _guard = RestoreMode(ver_path.clone(), 0o644);
            fs::set_permissions(&ver_path, fs::Permissions::from_mode(0o000)).unwrap();
            assert_eq!(
                b.get("v.txt", Some(&meta.version)).await.unwrap_err().tag(),
                "forbidden"
            );
        }
    }

    #[tokio::test]
    async fn get_version_succeeds_when_head_is_corrupt_or_missing() {
        let dir = tempfile::tempdir().unwrap();
        let b = FsBackend::new(dir.path());
        let meta = b
            .put("v.txt", b"data".to_vec(), Condition::None)
            .await
            .unwrap();
        assert_eq!(
            b.get("../bad", Some(&meta.version))
                .await
                .unwrap_err()
                .tag(),
            "invalid_argument"
        );

        let head = dir.path().join("heads/v.txt.o");
        fs::write(&head, b"{not json").unwrap();
        assert_eq!(b.get("v.txt", None).await.unwrap_err().tag(), "backend");
        assert_eq!(
            b.get("v.txt", Some(&meta.version)).await.unwrap().0,
            b"data"
        );

        fs::remove_file(&head).unwrap();
        assert_eq!(b.get("v.txt", None).await.unwrap_err().tag(), "not_found");
        assert_eq!(
            b.get("v.txt", Some(&meta.version)).await.unwrap().0,
            b"data"
        );
    }
}
