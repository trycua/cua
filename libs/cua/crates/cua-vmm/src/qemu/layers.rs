//! Which disk layers are in use, and the removal of those that are not.
//!
//! A layer is only named by the state file of a checkpoint, or by the header
//! of a disk on it: removing one that is needed destroys every disk above it.
//! So layers are only removed
//!
//! * under the exclusive golden lock ([`super::golden`]), which everything
//!   that makes, copies or moves a disk takes shared until the new disk and
//!   its state are written, in this and other processes, and
//! * after every entry's state and every disk chain was read. When one cannot
//!   be, which layers it needs is unknown, and all of them stay.
//!
//! This is the only code that judges or removes a layer. Cache cleanup
//! (`cua-disk`) goes through [`QemuRuntime::unused_layers`] and
//! [`QemuRuntime::remove_unused_layers`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::golden::{GoldenLock, collect_overlays, present, resolved, root_dirs, unknown};
use super::{EntryKind, GC_WAIT, LAYERS, QemuRuntime, QemuState, RUN_LINKS, export, next_backing};
use crate::error::{Result, VmmError};
use crate::host;

/// Why no layer can be judged while the shared golden lock is held.
pub(super) const BUSY: &str = "a VM is being created, forked, checkpointed, claimed or imported";

/// What the entries lead to, and the layers they do not.
struct Judged {
    states: Vec<QemuState>,
    used: BTreeSet<PathBuf>,
    unused: Vec<PathBuf>,
}

/// The disks reached so far, by canonical path.
struct Chains {
    root: PathBuf,
    root_real: PathBuf,
    imported: PathBuf,
    imported_real: PathBuf,
    used: BTreeSet<PathBuf>,
}

impl Chains {
    fn in_root(&self, path: &Path) -> bool {
        path.starts_with(&self.root) || path.starts_with(&self.root_real)
    }

    fn is_imported_raw(&self, real: &Path) -> bool {
        (real.starts_with(&self.imported) || real.starts_with(&self.imported_real))
            && std::fs::metadata(real).is_ok_and(|m| m.is_file() && m.len() > 0)
    }

    /// Adds `top` and the backing files under it. For a disk that is `live`
    /// (its entry has a state file) any backing file under the state root that
    /// is missing or not a qcow2 image is an error: what was under it cannot be
    /// known. A non-empty raw base file under `_imported/` and external base
    /// images outside the state root are exempt.
    fn follow(&mut self, top: PathBuf, live: bool) -> Result<()> {
        let mut next = Some(top);
        while let Some(path) = next.take() {
            let Some(real) = present(&path, std::fs::canonicalize(&path))? else {
                if live && self.in_root(&path) {
                    return Err(unknown(&path, "this layer of a disk is missing"));
                }
                break;
            };
            if self.used.contains(&real) {
                break;
            }
            let Some(backing) = present(&real, next_backing(&real))? else {
                if live && self.in_root(&real) {
                    return Err(unknown(&real, "this layer of a disk is missing"));
                }
                break;
            };
            next = backing;
            if live
                && next.is_none()
                && self.in_root(&real)
                && !export::is_qcow2(&real)
                && !self.is_imported_raw(&real)
            {
                return Err(unknown(&real, "this layer of a disk is no qcow2 image"));
            }
            self.used.insert(real);
        }
        Ok(())
    }
}

/// When the disk of VM `vm` became layer `file` (unix seconds), if it did:
/// `<vm>-<time>.qcow2` ([`super::unique_suffix`]).
fn frozen_at(file: &str, vm: &str) -> Option<u64> {
    let time = file
        .strip_prefix(vm)?
        .strip_prefix('-')?
        .strip_suffix(".qcow2")?;
    if !time.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let nanos = u128::from_str_radix(time, 16).ok()?;
    u64::try_from(nanos / 1_000_000_000).ok()
}

impl QemuRuntime {
    /// The layers no entry leads to; removes nothing. Fails when that cannot
    /// be told: a disk is being made (in this or another process), or some
    /// entry or disk cannot be read. Then every layer counts as in use.
    pub fn unused_layers(&self) -> Result<Vec<PathBuf>> {
        // Looking makes no state root (the lock file is in it).
        let layers = self.layers_dir();
        if present(&layers, std::fs::metadata(&layers))?.is_none() {
            return Ok(vec![]);
        }
        let lock = self.lock_goldens()?.ok_or_else(|| VmmError::other(BUSY))?;
        Ok(self.judge_layers(&lock)?.map_or(vec![], |j| j.unused))
    }

    /// Deletes the layers and imported checkpoints no entry leads to, as
    /// every VM delete does, and returns each unused layer with how its
    /// removal went. Never waits. Fails, with nothing deleted, where
    /// [`Self::unused_layers`] does.
    pub fn remove_unused_layers(&self) -> Result<Vec<(PathBuf, std::io::Result<()>)>> {
        let lock = self.lock_goldens()?.ok_or_else(|| VmmError::other(BUSY))?;
        self.gc_layers(&lock)
    }

    /// Gives VM `name` its disk back when an older cua was interrupted while
    /// it turned that disk into a layer (it moved the file away first; now
    /// see [`QemuRuntime::freeze`]). The caller owns the VM and does not hold
    /// the runtime lock. Waits a moment for disks being made, as one of them
    /// may be this one in another process. Also removes a disk that was never
    /// finished, which would hold on to its layer.
    pub(super) async fn recover_disk(&self, name: &str) -> Result<()> {
        if let Ok(st) = self.load(name)
            && st.kind == EntryKind::Instance
        {
            let _ = std::fs::remove_file(super::unfinished(&st.disk));
        }
        let missing = || -> Result<Option<QemuState>> {
            match self.load(name) {
                Ok(st) if self.lost_disk(&st)? => Ok(Some(st)),
                // The caller loads it again, and says what is wrong.
                _ => Ok(None),
            }
        };
        if missing()?.is_none() {
            return Ok(());
        }
        let deadline = tokio::time::Instant::now() + GC_WAIT;
        let lock = loop {
            if let Some(lock) = self.lock_goldens()? {
                break lock;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(VmmError::other(format!(
                    "the disk of '{name}' is missing, and cannot be looked for now: {BUSY}"
                )));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        match missing()? {
            Some(st) => self.put_disk_back(&st, &lock),
            None => Ok(()),
        }
    }

    /// Whether `st` is a VM whose disk file is not there, or was never
    /// written to (its overlay was cut short).
    fn lost_disk(&self, st: &QemuState) -> Result<bool> {
        Ok(st.kind == EntryKind::Instance
            && present(&st.disk, std::fs::symlink_metadata(&st.disk))?
                .is_none_or(|m| m.is_file() && m.len() == 0))
    }

    /// Moves the layer that was the disk of `st` back, when exactly one can
    /// have been: named after the VM, made in its lifetime, and used by
    /// nothing. Any other case is left as it is.
    fn put_disk_back(&self, st: &QemuState, _lock: &GoldenLock) -> Result<()> {
        let layers = self.layers_dir();
        let Some(listed) = present(&layers, std::fs::read_dir(&layers))? else {
            return Ok(());
        };
        let mut candidates = Vec::new();
        for e in listed {
            let e = e.map_err(|e| unknown(&layers, e))?;
            if e.file_name()
                .to_str()
                .and_then(|n| frozen_at(n, &st.name))
                // The state file's time is of whole seconds.
                .is_some_and(|at| at >= st.created_at)
            {
                candidates.push(e.path());
            }
        }
        if candidates.is_empty() {
            return Ok(());
        }
        // What every disk is on, and what every entry names.
        let mut used = BTreeSet::new();
        for (name, path) in root_dirs(&self.cfg.root)? {
            if name == RUN_LINKS {
                continue;
            }
            let mut overlays = BTreeMap::new();
            collect_overlays(&resolved(&path), &mut overlays)?;
            used.extend(overlays.into_values());
            if name == "_golden" || name == LAYERS || name == export::IMPORTED {
                continue;
            }
            let entry = name
                .to_str()
                .ok_or_else(|| unknown(&path, "its name is not UTF-8"))?;
            match self.read_state(entry) {
                Ok(other) => {
                    used.insert(resolved(&other.disk));
                    let snapshots = other.restore_from.iter().chain(&other.memory);
                    used.extend(snapshots.map(|s| resolved(&s.disk())));
                }
                Err(VmmError::NotFound(_)) => {}
                Err(e) => return Err(unknown(&self.state_path(entry), e)),
            }
        }
        candidates.retain(|c| !used.contains(&resolved(c)) && export::is_qcow2(c));
        let [layer] = candidates.as_slice() else {
            return Ok(());
        };
        std::fs::rename(layer, &st.disk)?;
        host::sync_parent(&st.disk)?;
        host::sync_parent(layer)?;
        tracing::warn!(sandbox = %st.name, layer = %layer.display(), "gave a VM back the disk an interrupted checkpoint had moved");
        Ok(())
    }

    /// [`Self::put_disk_back`] for every VM without a disk. One that stays so
    /// keeps every layer ([`Self::entry_state`]).
    fn put_disks_back(&self, lock: &GoldenLock) -> Result<()> {
        for st in self.all_states()? {
            if self.lost_disk(&st)? {
                self.put_disk_back(&st, lock)?;
            }
        }
        Ok(())
    }

    /// Deletes the layers and imported checkpoints no entry leads to. Fails,
    /// with nothing deleted, when any entry or disk that could name one
    /// cannot be read.
    pub(super) fn gc_layers(
        &self,
        lock: &GoldenLock,
    ) -> Result<Vec<(PathBuf, std::io::Result<()>)>> {
        self.put_disks_back(lock)?;
        let Some(judged) = self.judge_layers(lock)? else {
            return Ok(vec![]);
        };
        let mut removed = Vec::new();
        for path in judged.unused {
            tracing::debug!(layer = %path.display(), "removing unreferenced layer");
            let r = std::fs::remove_file(&path);
            if let Err(e) = &r {
                tracing::debug!(layer = %path.display(), error = %e, "an unreferenced layer was not deleted");
            }
            removed.push((path, r));
        }
        self.gc_imported(&judged.states, &judged.used);
        Ok(removed)
    }

    /// Tells the layers in use from the others. `None`: there is neither a
    /// layer nor an imported checkpoint. Only holds while `_lock` does.
    fn judge_layers(&self, _lock: &GoldenLock) -> Result<Option<Judged>> {
        let layers = self.layers_dir();
        let listed = match present(&layers, std::fs::read_dir(&layers))? {
            Some(rd) => rd
                .collect::<std::io::Result<Vec<_>>>()
                .map_err(|e| unknown(&layers, e))?,
            None if !self.cfg.root.join(export::IMPORTED).is_dir() => return Ok(None),
            None => vec![],
        };
        let (states, used) = self.used_disks()?;
        let mut unused = Vec::new();
        for e in listed {
            let path = e.path();
            if !e.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            // One whose real path cannot be told stays.
            let Ok(real) = std::fs::canonicalize(&path) else {
                continue;
            };
            if !used.contains(&real) {
                unused.push(path);
            }
        }
        Ok(Some(Judged {
            states,
            used,
            unused,
        }))
    }

    /// Every entry's state, and every disk the entries and golden snapshots
    /// lead to.
    fn used_disks(&self) -> Result<(Vec<QemuState>, BTreeSet<PathBuf>)> {
        let mut states = Vec::new();
        let (mut live, mut others) = (Vec::new(), Vec::new());
        for (name, path) in root_dirs(&self.cfg.root)? {
            // `_run` holds only links to entries. Layers and imported files
            // are in use only through an entry.
            if name == RUN_LINKS || name == LAYERS || name == export::IMPORTED {
                continue;
            }
            let state = if name == "_golden" {
                None
            } else {
                self.entry_state(&name, &path)?
            };
            // Fork overlays, a pending fork's snapshot, disks in the making.
            let mut overlays = BTreeMap::new();
            collect_overlays(&resolved(&path), &mut overlays)?;
            let Some(st) = state else {
                others.extend(overlays.into_keys());
                continue;
            };
            live.extend(overlays.into_keys());
            live.push(st.disk.clone());
            let snapshots = st.restore_from.iter().chain(&st.memory);
            live.extend(snapshots.map(|s| s.disk()));
            states.push(st);
        }
        let root = self.cfg.root.clone();
        let imported = root.join(export::IMPORTED);
        let mut chains = Chains {
            root_real: resolved(&root),
            root,
            imported_real: resolved(&imported),
            imported,
            used: BTreeSet::new(),
        };
        // First, as a chain ends where another one went on.
        for top in live {
            chains.follow(top, true)?;
        }
        for top in others {
            chains.follow(top, false)?;
        }
        Ok((states, chains.used))
    }

    /// The state of the entry in `dir`; `None` when it has no state file (a
    /// create that did not finish).
    fn entry_state(&self, name: &std::ffi::OsStr, dir: &Path) -> Result<Option<QemuState>> {
        let name = name
            .to_str()
            .ok_or_else(|| unknown(dir, "its name is not UTF-8"))?;
        let st = match self.read_state(name) {
            Ok(st) => st,
            Err(VmmError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(unknown(&self.state_path(name), e)),
        };
        // A base's disk is the user's image, theirs to remove.
        if st.kind == EntryKind::Base {
            return Ok(Some(st));
        }
        if present(&st.disk, std::fs::metadata(&st.disk))?.is_none() {
            // Deleted meanwhile, state and all; or its disk is a layer (a
            // checkpoint an older cua cut short) and which one is not clear.
            return match self.read_state(name) {
                Err(VmmError::NotFound(_)) => Ok(None),
                _ => Err(unknown(
                    &st.disk,
                    format_args!("the disk of '{name}' is missing"),
                )),
            };
        }
        if st.disk_format == "qcow2" && !export::is_qcow2(&st.disk) {
            return Err(unknown(
                &st.disk,
                format_args!("the disk of '{name}' is no qcow2 image"),
            ));
        }
        Ok(Some(st))
    }
}

#[cfg(test)]
#[path = "layers_tests.rs"]
mod tests;
