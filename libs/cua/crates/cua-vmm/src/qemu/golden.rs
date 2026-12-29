//! Who uses a golden snapshot, and the removal of those nobody does.
//!
//! A VM restored from a golden snapshot keeps its disk as an overlay on the
//! golden one for as long as it exists, and so do its checkpoints and their
//! forks. Removing a golden snapshot from under them destroys their disks,
//! running or not. So one is only removed
//!
//! * under the exclusive golden lock (`_golden.lock` in the state root, held
//!   across processes), which everything that makes, copies or moves a disk
//!   layered on a golden one takes shared ([`QemuRuntime::hold_goldens`])
//!   until the new disk and its state are written, and
//! * after reading every disk header and state file in the state root and
//!   finding none that leads to it. What cannot be read counts as a use.
//!
//! Disk layers are collected under the same lock ([`super::layers`]).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use super::{LAYERS, MemorySnapshot, QemuRuntime, RUN_LINKS, export, next_backing};
use crate::error::{Result, VmmError};

/// The lock file, in the state root.
const LOCK: &str = "_golden.lock";
/// `<TRASH_PREFIX><key>-<suffix>` in the golden root: a removed snapshot
/// whose files are being deleted.
const TRASH_PREFIX: &str = ".del-";
/// `<key><COLD_SUFFIX>` in the golden root: this configuration's VMs boot
/// cold (its image cannot take a restored VM's identity); holds why.
pub(super) const COLD_SUFFIX: &str = ".cold";
/// A cold marker is dropped after this long (see `gc_golden`).
const COLD_MARKER_TTL: Duration = Duration::from_secs(30 * 24 * 3600);

/// The golden lock, shared or exclusive, until dropped.
#[derive(Debug)]
pub(crate) struct GoldenLock(std::fs::File);

impl Drop for GoldenLock {
    fn drop(&mut self) {
        // Not left to the close: a child between fork and exec still has the
        // descriptor.
        let _ = self.0.unlock();
    }
}

/// Golden snapshots by directory name, with who uses each.
type Users = BTreeMap<OsString, BTreeSet<String>>;

pub(super) fn unknown(path: &Path, why: impl std::fmt::Display) -> VmmError {
    VmmError::other(format!(
        "cannot tell which disks are in use: {}: {why}",
        path.display()
    ))
}

/// `r`, with something that is gone (deleted meanwhile) as `None`.
pub(super) fn present<T>(path: &Path, r: std::io::Result<T>) -> Result<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(unknown(path, e)),
    }
}

pub(super) fn resolved(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The golden root as it is spelled and as it resolves: disks name their
/// backing files by canonical path, state files by the configured one.
struct GoldenPaths {
    spelled: PathBuf,
    real: PathBuf,
}

impl GoldenPaths {
    fn of(root: &Path) -> Self {
        Self {
            spelled: root.to_path_buf(),
            real: resolved(root),
        }
    }

    /// The golden snapshot `path` is in, or is.
    fn key(&self, path: &Path) -> Option<OsString> {
        let rest = path
            .strip_prefix(&self.real)
            .or_else(|_| path.strip_prefix(&self.spelled))
            .ok()?;
        match rest.components().next()? {
            Component::Normal(key) => Some(key.to_os_string()),
            _ => None,
        }
    }
}

/// What entry `name` in `dir` is called in messages, and the paths its state
/// file says it needs: its disk and the memory snapshots it restores. Read
/// loosely, so that a state file of another version of cua counts too.
fn entry_uses(dir: &Path, name: &str) -> Result<(String, Vec<PathBuf>)> {
    let file = dir.join("state.json");
    let Some(raw) = present(&file, std::fs::read(&file))? else {
        return Ok((format!("unfinished sandbox '{name}'"), vec![]));
    };
    let state: serde_json::Value = serde_json::from_slice(&raw).map_err(|e| unknown(&file, e))?;
    let kind = state["kind"]
        .as_str()
        .filter(|k| matches!(*k, "checkpoint" | "base"))
        .unwrap_or("sandbox");
    let mut paths = vec![&state["disk"]];
    for snapshot in ["restore_from", "memory"] {
        for field in ["dir", "disk", "ram_file", "state_file"] {
            paths.push(&state[snapshot][field]);
        }
    }
    let paths = paths.iter().filter_map(|p| p.as_str()).map(PathBuf::from);
    Ok((format!("{kind} '{name}'"), paths.collect()))
}

/// Adds the overlays under `dir` to `backing`, each with its backing file.
/// Symlinks in it are not followed: what they lead to is found where it is.
pub(super) fn collect_overlays(dir: &Path, backing: &mut BTreeMap<PathBuf, PathBuf>) -> Result<()> {
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Some(entries) = present(&dir, std::fs::read_dir(&dir))? else {
            continue;
        };
        for e in entries {
            let e = e.map_err(|e| unknown(&dir, e))?;
            let path = e.path();
            let Some(kind) = present(&path, e.file_type())? else {
                continue;
            };
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_file()
                && let Some(Some(b)) = present(&path, next_backing(&path))?
            {
                backing.insert(path, resolved(&b));
            }
        }
    }
    Ok(())
}

/// The directories in state root `root`, by name. A link to nothing is an
/// error: an entry moved to a volume that is not there now is still one.
pub(super) fn root_dirs(root: &Path) -> Result<Vec<(OsString, PathBuf)>> {
    let mut dirs = Vec::new();
    let Some(children) = present(root, std::fs::read_dir(root))? else {
        return Ok(dirs);
    };
    for child in children {
        let child = child.map_err(|e| unknown(root, e))?;
        let path = child.path();
        match present(&path, std::fs::metadata(&path))? {
            Some(m) if m.is_dir() => dirs.push((child.file_name(), path)),
            Some(_) => {}
            None if present(&path, std::fs::symlink_metadata(&path))?.is_some() => {
                return Err(unknown(&path, "a link to nothing"));
            }
            None => {}
        }
    }
    Ok(dirs)
}

impl QemuRuntime {
    pub(super) fn golden_root(&self) -> PathBuf {
        self.cfg.root.join("_golden")
    }

    fn golden_lock_file(&self) -> Result<std::fs::File> {
        std::fs::create_dir_all(&self.cfg.root)?;
        Ok(std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.cfg.root.join(LOCK))?)
    }

    /// Keeps every golden snapshot in place, in this and other processes,
    /// while the caller makes, copies or moves a disk that may be layered on
    /// one. Held until that disk and its state file are written; from then
    /// on they are the reference. Never taken twice by one task.
    pub(super) async fn hold_goldens(&self) -> Result<GoldenLock> {
        let file = self.golden_lock_file()?;
        // Removals hold the lock for a scan and a rename, but it blocks.
        tokio::task::spawn_blocking(move || file.lock_shared().map(|()| GoldenLock(file)))
            .await
            .map_err(|e| VmmError::other(e.to_string()))?
            .map_err(Into::into)
    }

    /// The exclusive golden lock, or `None` while a disk layered on a golden
    /// one may be in the making. Never waits: that can take as long as
    /// writing a VM's memory.
    pub(super) fn lock_goldens(&self) -> Result<Option<GoldenLock>> {
        let file = self.golden_lock_file()?;
        match file.try_lock() {
            Ok(()) => Ok(Some(GoldenLock(file))),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }

    /// Who uses each golden snapshot: the entries (and disk layers) whose
    /// disk chain or pending restore leads to it. Fails when any file that
    /// could name one cannot be read.
    fn golden_users(&self) -> Result<Users> {
        let mut users = Users::new();
        let golden = GoldenPaths::of(&self.golden_root());
        let mut backing = BTreeMap::new();
        // The paths each use starts from, and whose it is.
        let mut tops: Vec<(PathBuf, String)> = Vec::new();
        for (name, path) in root_dirs(&self.cfg.root)? {
            // `_run` holds only links to entries.
            if name == "_golden" || name == RUN_LINKS {
                continue;
            }
            let name = name.to_string_lossy();
            let shared = name == LAYERS || name == export::IMPORTED;
            let entry = if shared {
                None
            } else {
                let (label, named) = entry_uses(&path, &name)?;
                tops.extend(named.into_iter().map(|p| (p, label.clone())));
                Some(label)
            };
            let mut overlays = BTreeMap::new();
            collect_overlays(&resolved(&path), &mut overlays)?;
            tops.extend(overlays.keys().map(|p| {
                let label = entry.clone().unwrap_or_else(|| {
                    let file = p.file_name().unwrap_or_default().to_string_lossy();
                    format!("disk layer {name}/{file}")
                });
                (p.clone(), label)
            }));
            backing.append(&mut overlays);
        }
        for (top, label) in tops {
            let mut seen = BTreeSet::new();
            let mut next = Some(resolved(&top));
            while let Some(p) = next.take().filter(|p| seen.insert(p.clone())) {
                match golden.key(&p) {
                    Some(key) => {
                        users.entry(key).or_default().insert(label.clone());
                    }
                    None => next = backing.get(&p).cloned(),
                }
            }
        }
        Ok(users)
    }

    /// Takes golden snapshot `dir` out of use at once, for [`delete_all`]
    /// after the lock is released. Needs the exclusive lock.
    fn discard(&self, dir: &Path, _lock: &GoldenLock) -> std::io::Result<PathBuf> {
        let key = dir.file_name().unwrap_or_default().to_string_lossy();
        let trash = dir.with_file_name(format!("{TRASH_PREFIX}{key}-{}", super::unique_suffix()));
        std::fs::rename(dir, &trash)?;
        Ok(trash)
    }

    /// Removes golden snapshot `snap` (one that failed to restore). Refused,
    /// with nothing removed, while anything uses it.
    pub(crate) fn drop_golden(&self, snap: &MemorySnapshot) -> Result<()> {
        if !snap.golden {
            return Err(VmmError::invalid(format!(
                "{} is no golden snapshot",
                snap.dir.display()
            )));
        }
        self.drop_golden_dir(&snap.dir)
    }

    /// Removes the golden snapshot in `dir`. Refused, with nothing removed,
    /// while anything uses it, while a disk that may be layered on it is
    /// being made, and when some entry or disk cannot be read.
    pub fn drop_golden_dir(&self, dir: &Path) -> Result<()> {
        let root = self.golden_root();
        let Some(key) = dir
            .file_name()
            .filter(|_| dir.parent().is_some_and(|p| resolved(p) == resolved(&root)))
        else {
            return Err(VmmError::invalid(format!(
                "{} is not in {}",
                dir.display(),
                root.display()
            )));
        };
        let trash = {
            let Some(lock) = self.lock_goldens()? else {
                return Err(VmmError::invalid(format!(
                    "golden snapshot {} is kept: a VM is being created, forked, checkpointed or \
                     claimed, and its disk may be layered on it",
                    key.display()
                )));
            };
            if let Some(users) = self.golden_users()?.get(key) {
                let users: Vec<&str> = users.iter().map(String::as_str).collect();
                return Err(VmmError::invalid(format!(
                    "golden snapshot {} is kept: still used by {}",
                    key.display(),
                    users.join(", ")
                )));
            }
            match self.discard(dir, &lock) {
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
                other => other?,
            }
        };
        Ok(std::fs::remove_dir_all(trash)?)
    }

    /// Removes golden snapshots nothing uses beyond the
    /// [`super::QemuConfig::golden_keep`] most recently used, never `keep`
    /// (just recorded, its VM's disk about to be made).
    pub(super) fn gc_golden(&self, keep: &Path) {
        match self.discard_unused(self.cfg.golden_keep, Some(keep)) {
            Ok(trash) => delete_all(&trash),
            // The next recording collects again.
            Err(e) => tracing::debug!(error = %e, "golden QEMU snapshots not collected"),
        }
        let Ok(rd) = std::fs::read_dir(self.golden_root()) else {
            return;
        };
        for e in rd.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(TRASH_PREFIX) {
                // Left by a process that died while deleting it.
                let _ = std::fs::remove_dir_all(e.path());
                continue;
            }
            // Cold markers of configurations not started for a month (their
            // key names an image file that has likely changed since).
            let stale = name.ends_with(COLD_SUFFIX)
                && e.metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age > COLD_MARKER_TTL);
            if stale {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }

    /// Discards the golden snapshots nothing uses beyond the `budget` most
    /// recently used; those in use do not count against it.
    fn discard_unused(&self, budget: usize, keep: Option<&Path>) -> Result<Vec<PathBuf>> {
        let Some(rd) = present(&self.golden_root(), std::fs::read_dir(self.golden_root()))? else {
            return Ok(vec![]);
        };
        let lock = self.lock_goldens()?.ok_or_else(|| {
            VmmError::invalid(
                "golden snapshots are kept: a VM is being created, forked, checkpointed or claimed",
            )
        })?;
        let users = self.golden_users()?;
        let mut unused: Vec<(std::time::SystemTime, PathBuf)> = rd
            .flatten()
            .filter(|e| e.path().join("meta.json").is_file())
            // Not those being recorded or deleted.
            .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
            .filter(|e| !users.contains_key(&e.file_name()))
            .map(|e| {
                let t = crate::disk::last_used(&e.path()).unwrap_or(std::time::UNIX_EPOCH);
                (t, e.path())
            })
            .collect();
        unused.sort_by_key(|x| std::cmp::Reverse(x.0));
        let mut trash = Vec::new();
        for (_, p) in unused.into_iter().skip(budget) {
            if keep != Some(p.as_path()) {
                tracing::debug!(golden = %p.display(), "removing a golden QEMU snapshot");
                trash.push(self.discard(&p, &lock)?);
            }
        }
        Ok(trash)
    }

    /// Drops every golden snapshot nothing uses (the next start of each
    /// configuration records it again).
    pub fn clear_golden(&self) -> Result<()> {
        delete_all(&self.discard_unused(0, None)?);
        Ok(())
    }
}

/// Deletes discarded snapshots; what stays is deleted by the next
/// collection.
fn delete_all(trash: &[PathBuf]) {
    for p in trash {
        if let Err(e) = std::fs::remove_dir_all(p) {
            tracing::debug!(dir = %p.display(), error = %e, "a removed golden snapshot was not deleted");
        }
    }
}

#[cfg(test)]
#[path = "golden_tests.rs"]
mod tests;
