// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Small filesystem helpers shared by the export providers, so capture
//! plumbing stays identical across them. Reads only: everything they touch is
//! under a directory the provider resolved from its injected host's home.

use std::io::Write;
use std::path::Path;

use crate::bundle::BundleWriter;
use crate::{Result, TeleportError};

/// Add one on-disk file to the bundle, skipping it (not failing) when it can't
/// be read, or when a bundle can't carry its path (a `:` in a name, say): a
/// locked database, an absent optional file or one odd name never aborts a
/// transfer. Mode defaults to 0600 since these are all profile/credential data.
/// It is read no further than the bundle's size limit allows, so a huge file is
/// refused by the limit and not by running out of memory.
pub fn add_file_best_effort<W: Write>(
    writer: &mut BundleWriter<W>,
    disk: &Path,
    rel: &str,
) -> Result<()> {
    let Ok(mut file) = std::fs::File::open(disk) else {
        return Ok(());
    };
    match writer.add_reader(rel, 0o600, &mut file) {
        // Nothing is added when a read fails part-way.
        Err(TeleportError::Io(_)) => Ok(()),
        Err(TeleportError::InvalidEntryPath(_)) => {
            tracing::warn!("a file was left out: a bundle cannot carry its name");
            Ok(())
        }
        done => done,
    }
}

/// Recursively add a directory to the bundle under `bundle_prefix`. Unreadable
/// entries are skipped best-effort. Symlinks are not followed (only regular
/// files and directories are packed).
pub fn add_dir_recursive<W: Write>(
    writer: &mut BundleWriter<W>,
    disk: &Path,
    bundle_prefix: &str,
) -> Result<()> {
    let entries = match std::fs::read_dir(disk) {
        Ok(entries) => entries,
        Err(_) => return Ok(()),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let child_prefix = format!("{bundle_prefix}/{name}");
        // `is_dir`/`is_file` follow symlinks; `symlink_metadata` lets us skip
        // links so a profile symlink can't redirect the walk out of the tree.
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            add_dir_recursive(writer, &path, &child_prefix)?;
        } else if meta.is_file() {
            add_file_best_effort(writer, &path, &child_prefix)?;
        }
    }
    Ok(())
}

/// Total size of a directory's regular files (best-effort, follows nothing).
pub fn dir_len(dir: &Path) -> u64 {
    let mut total = 0;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => total += dir_len(&path),
                Ok(meta) if meta.is_file() => total += meta.len(),
                _ => {}
            }
        }
    }
    total
}

/// Size of one file, or 0 when it can't be stat'd.
pub fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

/// `Local Storage/` as items: the LevelDB is read from a private copy and its
/// values travel in the reserved `localstorage.json` entry, which the receiver
/// writes into the destination browser's own store (a raw copy of LevelDB
/// files would replace whatever the destination holds, and tear if the source
/// is running). Anything else under `Local Storage/` stays a file. When the
/// LevelDB cannot be read, the whole directory is copied as before.
pub fn add_local_storage<W: std::io::Write>(
    writer: &mut cua_teleport_bundle::bundle::BundleWriter<W>,
    profile_dir: &Path,
    disk: &Path,
    rel: &str,
) -> Result<()> {
    match cua_chromium_storage::read(&cua_chromium_storage::store_dir(profile_dir)) {
        Ok(items) => {
            if !items.is_empty() {
                writer.add_bytes(
                    cua_chromium_storage::LOCAL_STORAGE_ENTRY,
                    0o600,
                    &cua_teleport_bundle::local_storage::serialize(&items),
                )?;
            }
            if let Ok(entries) = std::fs::read_dir(disk) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name == "leveldb" {
                        continue;
                    }
                    let child = format!("{rel}/{name}");
                    match std::fs::symlink_metadata(&path) {
                        Ok(m) if m.is_file() => add_file_best_effort(writer, &path, &child)?,
                        Ok(m) if m.is_dir() => add_dir_recursive(writer, &path, &child)?,
                        _ => {}
                    }
                }
            }
            Ok(())
        }
        Err(e) => {
            tracing::warn!(error = %e, "localStorage could not be read as items; copying its files");
            add_dir_recursive(writer, disk, rel)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TransferScope;

    /// A sparse file larger than any memory: the limit refuses it before it is
    /// read, and it is not left out in silence.
    #[test]
    fn a_huge_file_meets_the_size_limit_not_the_memory() {
        let dir = tempfile::tempdir().unwrap();
        let huge = dir.path().join("huge");
        // More than can be reserved; ext4 has no larger file than 16 TiB.
        let len = 1 << if cfg!(target_os = "macos") { 50 } else { 43 };
        std::fs::File::create(&huge).unwrap().set_len(len).unwrap();
        let mut writer =
            BundleWriter::with_limit(Vec::new(), "p", "P", TransferScope::FullProfile, 64);
        let e = add_file_best_effort(&mut writer, &huge, "huge").unwrap_err();
        assert!(
            matches!(e, TeleportError::BundleTooLarge { limit_bytes: 64 }),
            "{e}"
        );
        // What cannot be read is still skipped.
        add_file_best_effort(&mut writer, dir.path(), "a-directory").unwrap();
        add_file_best_effort(&mut writer, &dir.path().join("none"), "none").unwrap();
    }

    /// One name no bundle can carry leaves out that file, not the session.
    #[cfg(unix)]
    #[test]
    fn a_name_a_bundle_cannot_carry_does_not_fail_the_export() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["12:30 notes", "\\\\server", "kept"] {
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }
        let mut writer = BundleWriter::new(Vec::new(), "p", "P", TransferScope::FullProfile);
        add_dir_recursive(&mut writer, dir.path(), "data").unwrap();
        let bytes = writer.finish().unwrap();
        let reader = crate::bundle::BundleReader::open(std::io::Cursor::new(bytes)).unwrap();
        let paths: Vec<_> = reader
            .header()
            .entries
            .iter()
            .map(|e| e.rel_path.as_str())
            .collect();
        assert_eq!(paths, ["data/kept"]);
    }
}
