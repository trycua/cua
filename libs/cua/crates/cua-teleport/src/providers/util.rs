// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Small filesystem helpers shared by the export providers, so capture
//! plumbing stays identical across them. Reads only: everything they touch is
//! under a directory the provider resolved from its injected host's home.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::bundle::BundleWriter;
use crate::plain_copy::PrivateCopy;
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

/// [`add_file_best_effort`] for a file that may be a live SQLite database. While
/// the browser runs, its latest commits can be only in the `-wal` beside the
/// file, or the file itself be half-written with a `-journal` to undo that. Then
/// a private copy with the log applied is added, so the one file in the bundle
/// is complete. A database whose log cannot be applied is left out: without it
/// the file is an older or a torn one.
pub fn add_database_best_effort<W: Write>(
    writer: &mut BundleWriter<W>,
    disk: &Path,
    rel: &str,
) -> Result<()> {
    let has_log = ["-wal", "-journal"].iter().any(|suffix| {
        let mut log = disk.as_os_str().to_owned();
        log.push(suffix);
        file_len(&PathBuf::from(log)) > 0
    });
    if !has_log {
        return add_file_best_effort(writer, disk, rel);
    }
    match settled_copy(disk) {
        Ok(copy) => add_file_best_effort(writer, copy.path(), rel),
        Err(error) => {
            tracing::warn!(%error, "a database was left out: its log could not be applied");
            Ok(())
        }
    }
}

/// A private copy of the database `disk` with its log applied, in one file.
fn settled_copy(disk: &Path) -> Result<PrivateCopy> {
    let copy = PrivateCopy::of("a browser database", disk)?;
    let settle = || -> rusqlite::Result<String> {
        let conn = rusqlite::Connection::open(copy.path())?;
        // Reading rolls a hot journal back; leaving WAL mode checkpoints it.
        conn.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))?;
        conn.query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
    };
    match settle() {
        Ok(mode) if mode.eq_ignore_ascii_case("delete") => Ok(copy),
        Ok(mode) => Err(TeleportError::Provider(format!("it stays in {mode} mode"))),
        Err(e) => Err(TeleportError::Provider(e.to_string())),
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

/// Hard per-database time budget for a count. Databases open
/// immutably (no lock wait) so this is only a defensive cap against a
/// pathological read; one item can never stall the whole manifest.
const SQLITE_COUNT_BUDGET: Duration = Duration::from_millis(400);

/// `SELECT count(*)` over one table of a browser's SQLite database. Pure: path +
/// table in, `Option<count>` out; `None` when the file is missing, unreadable,
/// corrupt, the table is absent, or the count exceeds the time budget — the
/// consent UI then falls back to the byte size.
///
/// The database is opened as an **immutable** read-only URI, so SQLite reads the
/// file bytes directly and ignores the WAL and file locks. That means the count
/// works — quickly — while the browser is running and holding a write lock (the count
/// may be slightly stale, which is fine for a consent preview) instead of
/// blocking on the busy-timeout for seconds and then failing.
pub fn count_sqlite_rows(path: &Path, table: &str) -> Option<u64> {
    if !path.is_file() {
        return None;
    }
    let uri = format!("file:{}?mode=ro&immutable=1", encode_sqlite_uri_path(path));
    let table = table.to_string();

    // Run the count on a scratch thread with a hard timeout: `immutable=1` means
    // it shouldn't block, but this guarantees the manifest never stalls on one
    // database. If the thread outlives the budget its result is simply dropped.
    let (sender, receiver) = std::sync::mpsc::sync_channel::<Option<u64>>(1);
    std::thread::spawn(move || {
        let count = (|| {
            let conn = rusqlite::Connection::open_with_flags(
                uri.as_str(),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
            )
            .ok()?;
            // Never wait on a lock (immutable already avoids it; belt and braces).
            let _ = conn.busy_timeout(Duration::from_millis(0));
            // `table` is always a hard-coded constant here; still quote it defensively.
            let sql = format!("SELECT count(*) FROM \"{table}\"");
            conn.query_row(&sql, [], |row| row.get::<_, i64>(0))
                .ok()
                .map(|count| count as u64)
        })();
        let _ = sender.send(count);
    });
    receiver.recv_timeout(SQLITE_COUNT_BUDGET).ok().flatten()
}

/// Percent-encode the characters significant in a SQLite `file:` URI (`%`, `?`,
/// `#`) so a profile path can't be misread as a URI query/fragment. `%` is
/// escaped first to avoid double-decoding. Profile paths are normally
/// plain, so this is usually a no-op.
fn encode_sqlite_uri_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '?' => out.push_str("%3F"),
            '#' => out.push_str("%23"),
            other => out.push(other),
        }
    }
    out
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

    #[test]
    fn encodes_uri_significant_characters_only() {
        // A normal profile path is left untouched.
        assert_eq!(
            encode_sqlite_uri_path(Path::new("/home/x/Library/Chrome/Default/Cookies")),
            "/home/x/Library/Chrome/Default/Cookies"
        );
        // `%` is escaped first, then `?` and `#`.
        assert_eq!(
            encode_sqlite_uri_path(Path::new("/tmp/a?b#c%d/Cookies")),
            "/tmp/a%3Fb%23c%25d/Cookies"
        );
    }

    /// Exports `disk` and opens what the bundle carries.
    fn exported(disk: &Path) -> Option<(tempfile::TempDir, rusqlite::Connection)> {
        let mut writer = BundleWriter::new(Vec::new(), "p", "P", TransferScope::FullProfile);
        add_database_best_effort(&mut writer, disk, "db").unwrap();
        let bytes = writer.finish().unwrap();
        let entries = crate::bundle::BundleReader::open(std::io::Cursor::new(bytes))
            .unwrap()
            .read_all()
            .unwrap();
        let entry = entries.first()?;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("db"), &entry.bytes).unwrap();
        let conn = rusqlite::Connection::open(dir.path().join("db")).unwrap();
        Some((dir, conn))
    }

    /// A transaction caught half-way is undone, not carried.
    #[test]
    fn a_half_written_database_is_rolled_back_in_the_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("live");
        let mut conn = rusqlite::Connection::open(&live).unwrap();
        conn.execute_batch(
            "PRAGMA cache_size=1; CREATE TABLE t (n INTEGER, pad BLOB);
             INSERT INTO t VALUES (1, zeroblob(100000));",
        )
        .unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute_batch("UPDATE t SET n = 2; INSERT INTO t VALUES (3, zeroblob(900000));")
            .unwrap();
        // What a crash, or a copy taken now, sees: the file and its journal.
        let caught = dir.path().join("caught");
        std::fs::copy(&live, &caught).unwrap();
        std::fs::copy(
            dir.path().join("live-journal"),
            dir.path().join("caught-journal"),
        )
        .unwrap();
        drop(tx);
        let before = std::fs::read(&caught).unwrap();
        let (_dir, copy) = exported(&caught).expect("carried");
        let rows: Vec<i64> = copy
            .prepare("SELECT n FROM t")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(rows, [1]);
        assert_eq!(
            std::fs::read(&caught).unwrap(),
            before,
            "the original is untouched"
        );
    }

    /// Without its log it is not the database: left out, the export goes on.
    #[test]
    fn a_database_whose_log_cannot_be_applied_is_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("db");
        std::fs::write(&disk, b"not a database, but long enough to be looked at").unwrap();
        assert!(settled_copy(&disk).is_err());
        std::fs::write(dir.path().join("db-wal"), b"log").unwrap();
        assert!(exported(&disk).is_none());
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
