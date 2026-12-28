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

use super::golden::{GoldenLock, collect_overlays, present, resolved, root_dirs, unknown};
use super::{EntryKind, LAYERS, QemuRuntime, QemuState, RUN_LINKS, export, next_backing};
use crate::error::{Result, VmmError};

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

    /// Deletes the layers and imported checkpoints no entry leads to. Fails,
    /// with nothing deleted, when any entry or disk that could name one
    /// cannot be read.
    pub(super) fn gc_layers(
        &self,
        lock: &GoldenLock,
    ) -> Result<Vec<(PathBuf, std::io::Result<()>)>> {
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
        let st = match self.load(name) {
            Ok(st) => st,
            Err(VmmError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(unknown(&self.state_path(name), e)),
        };
        // A base's disk is the user's image, theirs to remove.
        if st.kind == EntryKind::Base {
            return Ok(Some(st));
        }
        if present(&st.disk, std::fs::metadata(&st.disk))?.is_none() {
            // Deleted meanwhile, state and all; or its disk became a layer
            // (a checkpoint cut short) that nothing names yet.
            return match self.load(name) {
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
