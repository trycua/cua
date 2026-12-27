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

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::golden::{GoldenLock, collect_overlays, present, resolved, root_dirs, unknown};
use super::{EntryKind, LAYERS, QemuRuntime, QemuState, RUN_LINKS, export, next_backing};
use crate::error::{Result, VmmError};

/// The disks reached so far, by canonical path.
struct Chains {
    layers: PathBuf,
    layers_real: PathBuf,
    used: BTreeSet<PathBuf>,
}

impl Chains {
    fn is_layer(&self, path: &Path) -> bool {
        path.starts_with(&self.layers) || path.starts_with(&self.layers_real)
    }

    /// Adds `top` and the backing files under it. For a disk that is `live`
    /// (its entry has a state file) a layer that is missing or no qcow2 image
    /// is an error: what was under it cannot be known.
    fn follow(&mut self, top: PathBuf, live: bool) -> Result<()> {
        let mut next = Some(top);
        while let Some(path) = next.take() {
            let Some(real) = present(&path, std::fs::canonicalize(&path))? else {
                if live && self.is_layer(&path) {
                    return Err(unknown(&path, "this layer of a disk is missing"));
                }
                break;
            };
            if self.used.contains(&real) {
                break;
            }
            next = present(&real, next_backing(&real))?.flatten();
            if live && next.is_none() && self.is_layer(&real) && !export::is_qcow2(&real) {
                return Err(unknown(&real, "this layer of a disk is no qcow2 image"));
            }
            self.used.insert(real);
        }
        Ok(())
    }
}

impl QemuRuntime {
    /// Deletes the layers and imported checkpoints no entry leads to. Fails,
    /// with nothing deleted, when any entry or disk that could name one
    /// cannot be read.
    pub(super) fn gc_layers(&self, _lock: &GoldenLock) -> Result<()> {
        let layers = self.layers_dir();
        let listed = match present(&layers, std::fs::read_dir(&layers))? {
            Some(rd) => rd
                .collect::<std::io::Result<Vec<_>>>()
                .map_err(|e| unknown(&layers, e))?,
            None if !self.cfg.root.join(export::IMPORTED).is_dir() => return Ok(()),
            None => vec![],
        };
        let (states, used) = self.used_disks()?;
        for e in listed {
            let path = e.path();
            if !e.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            // One whose real path cannot be told stays.
            let Ok(real) = std::fs::canonicalize(&path) else {
                continue;
            };
            if used.contains(&real) {
                continue;
            }
            tracing::debug!(layer = %path.display(), "removing unreferenced layer");
            if let Err(e) = std::fs::remove_file(&path) {
                tracing::debug!(layer = %path.display(), error = %e, "an unreferenced layer was not deleted");
            }
        }
        self.gc_imported(&states, &used);
        Ok(())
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
        let layers = self.layers_dir();
        let mut chains = Chains {
            layers_real: resolved(&layers),
            layers,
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
