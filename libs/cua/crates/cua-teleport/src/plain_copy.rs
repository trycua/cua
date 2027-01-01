// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Data-only file copies for browser databases.
//!
//! `std::fs::copy` on macOS clones or `fcopyfile`s the source, which carries
//! its extended attributes (`com.apple.provenance`, `com.apple.quarantine`),
//! ACLs and flags to the destination. Newer macOS refuses that metadata write
//! with EPERM for files a browser owns, even when a plain read succeeds. The
//! export only needs the bytes, so these copies open, read and write.
//!
//! The copies hold cookies, saved passwords and key databases, so nobody but
//! this user may ever read them: the directory is created owner-only (never
//! narrowed afterwards), each file is created new and owner-only, and the
//! whole directory goes away with the [`PrivateCopy`], also on an error.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use crate::TeleportError;

/// Copies the bytes of `src` to a new owner-only file at `dst`, carrying no
/// xattrs, ACLs or flags. Refuses a `dst` that exists, a symlink included.
fn copy_data_only(src: &Path, dst: &Path) -> io::Result<u64> {
    let mut from = File::open(src)?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut to = options.open(dst)?;
    let n = io::copy(&mut from, &mut to)?;
    to.sync_all()?;
    Ok(n)
}

/// A failed [`copy_data_only`], naming the file and, for a denied read, the
/// permission that usually fixes it.
fn copy_failed(what: &str, src: &Path, e: &io::Error) -> TeleportError {
    let hint = if e.kind() == io::ErrorKind::PermissionDenied {
        ". Cua could not read it: grant Full Disk Access to cua-spacesd \
         (System Settings > Privacy & Security), then retry"
    } else {
        ""
    };
    TeleportError::Provider(format!(
        "copying {what} failed: {e} ({}){hint}",
        src.display()
    ))
}

/// A new directory only this user can enter, removed with everything in it on
/// drop.
fn private_dir() -> io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("cua-teleport-");
    // `tempfile` leaves a directory's mode to the umask unless told otherwise.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.tempdir()
}

/// A private copy of a SQLite database and its sidecars, deleted on drop.
pub(crate) struct PrivateCopy {
    _dir: tempfile::TempDir,
    db: PathBuf,
}

impl PrivateCopy {
    /// Copies `src` (`what` in errors) and its `-wal`, `-shm` and `-journal`
    /// sidecars. The browser may be running: a WAL-mode database keeps recent
    /// commits only in `-wal`, and a rollback-journal database mid-write has a
    /// hot `-journal`; copying the main file alone would miss or tear them.
    /// SQLite replays or rolls back the sidecars on open, so the copy reads as
    /// a consistent snapshot while the original is never opened by SQLite,
    /// locked or modified. A sidecar that is there and cannot be copied is an
    /// error: without it the copy reads as an older or torn database. Only
    /// `-shm` may fail (Windows locks it): SQLite rebuilds it from `-wal`.
    pub(crate) fn of(what: &str, src: &Path) -> Result<Self, TeleportError> {
        let fail = |e: &dyn std::fmt::Display| {
            TeleportError::Provider(format!("private copy of {what}: {e}"))
        };
        let name = src.file_name().ok_or_else(|| fail(&"no file name"))?;
        let dir = private_dir().map_err(|e| fail(&e))?;
        let db = dir.path().join(name);
        // Sidecars first: a checkpoint between the two copies then only makes
        // the main file newer than the log, which replays idempotently.
        for suffix in ["-wal", "-shm", "-journal"] {
            let with_suffix = |p: &Path| {
                let mut s = p.as_os_str().to_owned();
                s.push(suffix);
                PathBuf::from(s)
            };
            let from = with_suffix(src);
            if from.is_file() {
                match copy_data_only(&from, &with_suffix(&db)) {
                    // Checkpointed or committed since: the main file has it.
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) if suffix != "-shm" => return Err(copy_failed(what, &from, &e)),
                    _ => {}
                }
            }
        }
        copy_data_only(src, &db).map_err(|e| copy_failed(what, src, &e))?;
        Ok(Self { _dir: dir, db })
    }

    /// The copied database.
    pub(crate) fn path(&self) -> &Path {
        &self.db
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_copy_takes_the_sidecars_and_leaves_nothing_behind() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("Login Data");
        std::fs::write(&src, b"main").unwrap();
        std::fs::write(d.path().join("Login Data-wal"), b"wal").unwrap();
        let copy = PrivateCopy::of("Login Data", &src).unwrap();
        let dir = copy.path().parent().unwrap().to_path_buf();
        assert_eq!(std::fs::read(copy.path()).unwrap(), b"main");
        assert_eq!(std::fs::read(dir.join("Login Data-wal")).unwrap(), b"wal");
        drop(copy);
        assert!(!dir.exists());
        assert!(PrivateCopy::of("Login Data", &d.path().join("absent")).is_err());
    }

    /// A database without its log is an older one, not a copy.
    #[cfg(unix)]
    #[test]
    fn a_log_that_cannot_be_copied_fails_the_copy() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("Cookies");
        std::fs::write(&src, b"main").unwrap();
        for (suffix, needed) in [("-wal", true), ("-journal", true), ("-shm", false)] {
            let sidecar = d.path().join(format!("Cookies{suffix}"));
            std::fs::write(&sidecar, b"newer").unwrap();
            std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o000)).unwrap();
            if File::open(&sidecar).is_ok() {
                return; // root reads everything
            }
            let copy = PrivateCopy::of("Cookies", &src);
            assert_eq!(copy.is_err(), needed, "{suffix}");
            if let Err(e) = copy {
                assert!(e.to_string().contains(&format!("Cookies{suffix}")), "{e}");
            }
            std::fs::remove_file(&sidecar).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn copies_are_owner_only_whatever_the_source_mode() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("key4.db");
        for name in ["key4.db", "key4.db-wal"] {
            let p = d.path().join(name);
            std::fs::write(&p, b"secret").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let copy = PrivateCopy::of("key4.db", &src).unwrap();
        let dir = copy.path().parent().unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(dir), 0o700);
        assert_eq!(mode(copy.path()), 0o600);
        assert_eq!(mode(&dir.join("key4.db-wal")), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn a_copy_never_writes_through_a_planted_link() {
        let d = tempfile::tempdir().unwrap();
        let (src, victim, dst) = (
            d.path().join("src"),
            d.path().join("victim"),
            d.path().join("dst"),
        );
        std::fs::write(&src, b"secret").unwrap();
        std::fs::write(&victim, b"mine").unwrap();
        std::os::unix::fs::symlink(&victim, &dst).unwrap();
        assert!(copy_data_only(&src, &dst).is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"mine");
    }
}
