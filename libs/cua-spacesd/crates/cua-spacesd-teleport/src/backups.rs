// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Keeping what an import overwrites, and putting it back.
//!
//! Before an import replaces a file, the file's bytes and metadata go into the
//! delivery's own directory, `backups/<delivery>/` in the ledger directory
//! (0700, files 0600). The ledger names that copy, so a wipe restores the file
//! instead of deleting it. No path is ever reached through a symlink.
//!
//! The same directory holds the delivery's journal: one line per file and per
//! item merged into a store, on disk before the file or the store changes. It
//! goes once the ledger is written. A journal that is still there belongs to an
//! import that was cut off, and is undone.
//!
//! Some files only make sense together: a SQLite database with its `-wal`,
//! `-shm` and `-journal`, and all files of a LevelDB directory. Mixing two
//! generations of them corrupts the store, so [`companions`] are set aside and
//! put back with the file they belong to.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::ledger::{
    create_new_private, create_private_dir_all, probe, replace_with, sync_dir, FileRef, ItemRef,
    KeychainRef, Probe,
};

const JOURNAL: &str = "journal";
const SQLITE_SUFFIXES: [&str; 3] = ["-wal", "-shm", "-journal"];
const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";

/// The kept copy of a file an import replaced.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Backup {
    /// The copy, relative to the store's backup directory.
    pub file: PathBuf,
    /// SHA-256 of the content, hex.
    pub sha256: String,
    /// Permission bits (Unix).
    pub mode: Option<u32>,
    /// Owner and group (Unix).
    pub owner: Option<(u32, u32)>,
    /// Last modification.
    pub modified: Option<SystemTime>,
    /// Extended attributes, values in hex (Unix).
    #[serde(default)]
    pub xattrs: Vec<(String, String)>,
}

fn invalid(why: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

/// Opens a regular file for reading, never through a symlink and never
/// blocking on a FIFO.
pub(crate) fn open_regular(path: &Path) -> io::Result<File> {
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(not(unix))]
    if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(invalid(format!("{} is a symlink", path.display())));
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid(format!("{} is not a regular file", path.display())));
    }
    Ok(file)
}

/// Copies `from` into `to` and returns the content's SHA-256, hex.
fn copy_digest(from: &mut File, to: &mut File) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 128 * 1024];
    loop {
        let n = match from.read(&mut buffer) {
            Ok(0) => return Ok(hex::encode(hasher.finalize())),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hasher.update(&buffer[..n]);
        to.write_all(&buffer[..n])?;
    }
}

/// Attributes the platform will not let us read are left out.
#[cfg(unix)]
fn read_xattrs(file: &File) -> Vec<(String, String)> {
    use xattr::FileExt;
    let Ok(names) = file.list_xattr() else {
        return Vec::new();
    };
    names
        .filter_map(|name| {
            let value = file.get_xattr(&name).ok()??;
            Some((name.into_string().ok()?, hex::encode(value)))
        })
        .collect()
}

impl Backup {
    /// Puts the kept file back at `dest`, atomically, with its metadata. The
    /// kept copy stays: it goes once the ledger no longer names it.
    pub(crate) fn restore(&self, backups: &Path, dest: &Path) -> io::Result<()> {
        let mut from = self.open(backups)?;
        replace_with(dest, true, |to| {
            if copy_digest(&mut from, to)? != self.sha256 {
                return Err(invalid(format!(
                    "the kept copy of {} is damaged",
                    dest.display()
                )));
            }
            #[cfg(unix)]
            self.restore_unix_metadata(to)?;
            if let Some(modified) = self.modified {
                to.set_modified(modified)?;
            }
            Ok(())
        })
    }

    #[cfg(unix)]
    fn restore_unix_metadata(&self, to: &File) -> io::Result<()> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if let Some((uid, gid)) = self.owner {
            let now = to.metadata()?;
            if (now.uid(), now.gid()) != (uid, gid) {
                if let Err(err) = std::os::unix::fs::fchown(to, Some(uid), Some(gid)) {
                    // SAFETY: geteuid has no preconditions and cannot fail.
                    let unprivileged = unsafe { libc::geteuid() } != 0;
                    if !(unprivileged
                        && uid == now.uid()
                        && err.raw_os_error() == Some(libc::EPERM))
                    {
                        return Err(err);
                    }
                }
            }
        }
        for (name, value) in &self.xattrs {
            // Some belong to the system and cannot be set; the file matters more.
            if let Ok(value) = hex::decode(value) {
                let _ = xattr::FileExt::set_xattr(to, name, &value);
            }
        }
        // Last: changing the owner clears set-user-ID bits.
        if let Some(mode) = self.mode {
            to.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        Ok(())
    }

    fn open(&self, backups: &Path) -> io::Result<File> {
        let plain = self
            .file
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
        if !plain {
            return Err(invalid(format!("not a backup: {}", self.file.display())));
        }
        match probe(backups, &self.file) {
            Ok(Probe::Present(_)) => open_regular(&backups.join(&self.file)),
            Ok(Probe::Missing) => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("the kept copy {} is missing", self.file.display()),
            )),
            Err(why) => Err(invalid(why.to_string())),
        }
    }

    /// True if the kept file is a SQLite database.
    pub(crate) fn is_sqlite(&self, backups: &Path) -> bool {
        self.open(backups).is_ok_and(has_sqlite_header)
    }
}

/// One line of a delivery's journal.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum JournalLine {
    /// Always first.
    Begin {
        import_id: String,
        provider: String,
    },
    File(FileRef),
    Directory(PathBuf),
    /// Merged into a store that is not the import's own.
    Item(ItemRef),
    Keychain(KeychainRef),
}

/// Where one running delivery keeps what it replaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Vault {
    /// The store's root; imports may not write below it.
    pub ledgers: PathBuf,
    /// The store's backup directory.
    pub backups: PathBuf,
    /// The home the delivery is confined to.
    pub home: PathBuf,
    pub seq: u64,
    pub import_id: String,
    pub provider: String,
    pub kept: u64,
}

impl Vault {
    fn dir(&self) -> PathBuf {
        self.backups.join(self.seq.to_string())
    }

    /// Copies the file at `path` into this delivery's directory.
    pub(crate) fn keep(&mut self, path: &Path) -> io::Result<Backup> {
        let mut from = open_regular(path)?;
        let meta = from.metadata()?;
        let dir = self.dir();
        create_private_dir_all(&dir)?;
        let name = self.kept.to_string();
        self.kept += 1;
        let mut to = create_new_private(&dir.join(&name))?;
        let sha256 = copy_digest(&mut from, &mut to)?;
        // Its directory entry becomes durable with the journal line naming it.
        to.sync_all()?;
        #[cfg(unix)]
        let (mode, owner, xattrs) = {
            use std::os::unix::fs::MetadataExt;
            (
                Some(meta.mode() & 0o7777),
                Some((meta.uid(), meta.gid())),
                read_xattrs(&from),
            )
        };
        #[cfg(not(unix))]
        let (mode, owner, xattrs) = (None, None, Vec::new());
        Ok(Backup {
            file: Path::new(&self.seq.to_string()).join(name),
            sha256,
            mode,
            owner,
            // Times before 1970 cannot be written down.
            modified: meta
                .modified()
                .ok()
                .filter(|t| t.duration_since(SystemTime::UNIX_EPOCH).is_ok()),
            xattrs,
        })
    }

    /// Adds `lines` to the journal; `durable` waits until they are on disk.
    pub(crate) fn journal(&self, lines: &[JournalLine], durable: bool) -> io::Result<()> {
        let dir = self.dir();
        let path = dir.join(JOURNAL);
        let mut bytes = Vec::new();
        let mut started = false;
        let mut file = match File::options().append(true).open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                create_private_dir_all(&dir)?;
                let begin = JournalLine::Begin {
                    import_id: self.import_id.clone(),
                    provider: self.provider.clone(),
                };
                serde_json::to_writer(&mut bytes, &begin)?;
                bytes.push(b'\n');
                started = true;
                create_new_private(&path)?
            }
            Err(e) => return Err(e),
        };
        for line in lines {
            serde_json::to_writer(&mut bytes, line)?;
            bytes.push(b'\n');
        }
        file.write_all(&bytes)?;
        if durable {
            file.sync_all()?;
            sync_dir(&dir);
        }
        if started {
            sync_dir(&self.backups);
        }
        Ok(())
    }
}

/// The delivery directories in `backups`, by delivery number.
pub(crate) fn deliveries(backups: &Path) -> io::Result<Vec<u64>> {
    let entries = match std::fs::read_dir(backups) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut found = Vec::new();
    for entry in entries {
        found.extend(
            entry?
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u64>().ok()),
        );
    }
    found.sort_unstable();
    Ok(found)
}

/// Where the journal of delivery `seq` is.
pub(crate) fn journal_path(backups: &Path, seq: u64) -> PathBuf {
    backups.join(seq.to_string()).join(JOURNAL)
}

/// The journal of delivery `seq`, `None` when it has none. A last line that
/// was cut off is ignored: its file had not changed yet.
pub(crate) fn read_journal(backups: &Path, seq: u64) -> io::Result<Option<Vec<JournalLine>>> {
    let mut bytes = Vec::new();
    match open_regular(&journal_path(backups, seq)) {
        Ok(mut file) => file.read_to_end(&mut bytes)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let whole = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |n| n + 1);
    bytes[..whole]
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).map_err(|e| invalid(format!("journal: {e}"))))
        .collect::<io::Result<_>>()
        .map(Some)
}

/// Deletes the kept files of delivery `seq` that `needed` does not name, and
/// its directory once empty. A delivery that still has a journal is not done.
pub(crate) fn drop_unneeded(
    backups: &Path,
    seq: u64,
    needed: impl Fn(&Path) -> bool,
) -> io::Result<()> {
    let name = PathBuf::from(seq.to_string());
    let dir = backups.join(&name);
    if std::fs::symlink_metadata(&dir)?.file_type().is_symlink()
        || journal_path(backups, seq).try_exists()?
    {
        return Ok(());
    }
    let mut left = false;
    for entry in std::fs::read_dir(&dir)? {
        let file = name.join(entry?.file_name());
        if needed(&file) {
            left = true;
        } else {
            std::fs::remove_file(backups.join(&file))?;
        }
    }
    if left {
        Ok(())
    } else {
        std::fs::remove_dir(&dir)
    }
}

fn has_sqlite_header(mut file: File) -> bool {
    let mut header = [0u8; 16];
    file.read_exact(&mut header).is_ok() && &header == SQLITE_HEADER
}

pub(crate) fn is_sqlite(path: &Path) -> bool {
    open_regular(path).is_ok_and(has_sqlite_header)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// True for the content of a SQLite database.
pub(crate) fn is_sqlite_content(bytes: &[u8]) -> bool {
    bytes.starts_with(SQLITE_HEADER)
}

/// The database a `-wal`, `-shm` or `-journal` file is named after.
fn sqlite_main(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_str()?;
    let main = SQLITE_SUFFIXES.iter().find_map(|s| name.strip_suffix(s))?;
    Some(path.with_file_name(main))
}

fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

fn is_leveldb_manifest(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str());
    name.and_then(|n| n.strip_prefix("MANIFEST-"))
        .is_some_and(is_number)
}

/// True if LevelDB names its files like this.
fn is_leveldb_name(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    matches!(name, "CURRENT" | "LOCK" | "LOG" | "LOG.old")
        || is_leveldb_manifest(path)
        || name.split_once('.').is_some_and(|(number, extension)| {
            is_number(number) && matches!(extension, "ldb" | "sst" | "log" | "dbtmp")
        })
}

/// The files of the LevelDB that `path` is or will be a part of; none when
/// its directory holds no LevelDB, and `path` does not start one.
fn leveldb_files(path: &Path) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    // Checked first: listing a large directory for every file in it is slow.
    let Some(dir) = path.parent().filter(|_| is_leveldb_name(path)) else {
        return Ok(files);
    };
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(files),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() && is_leveldb_name(&entry.path()) {
            files.push(entry.path());
        }
    }
    if !is_leveldb_manifest(path) && !files.iter().any(|f| is_leveldb_manifest(f)) {
        files.clear();
    }
    Ok(files)
}

/// True if the file at `path` is part of a store that consists of several.
pub(crate) fn is_part(path: &Path) -> io::Result<bool> {
    if sqlite_main(path).is_some_and(|main| is_sqlite(&main)) {
        return Ok(true);
    }
    Ok(leveldb_files(path)?.iter().any(|f| f == path))
}

/// The other files of the store that `dest` is, or is part of. `sqlite` says
/// that `dest` is a SQLite database.
pub(crate) fn companions(dest: &Path, sqlite: bool) -> io::Result<Vec<PathBuf>> {
    let mut found = leveldb_files(dest)?;
    found.retain(|f| f != dest);
    if sqlite {
        for suffix in SQLITE_SUFFIXES {
            let path = with_suffix(dest, suffix);
            if std::fs::symlink_metadata(&path).is_ok() {
                found.push(path);
            }
        }
    }
    Ok(found)
}

/// The file that stands for the whole store `path`, a part of one, belongs to:
/// whoever replaced it replaced `path` too, even if `path` was not there.
pub(crate) fn anchor(path: &Path) -> Option<PathBuf> {
    if is_leveldb_name(path) {
        return Some(path.with_file_name("CURRENT"));
    }
    sqlite_main(path)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn foreign_gid() -> Option<u32> {
        // SAFETY: getegid has no preconditions and cannot fail.
        let egid = unsafe { libc::getegid() };
        // SAFETY: passing 0 queries the supplementary group count without writing.
        let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
        if count < 0 {
            return None;
        }
        let mut groups = vec![0 as libc::gid_t; count as usize];
        // SAFETY: groups has space for `count` gid_t elements.
        let read = unsafe { libc::getgroups(count, groups.as_mut_ptr()) };
        if read < 0 {
            return None;
        }
        groups.truncate(read as usize);
        [0, 1, 2, 65_534, 999_999]
            .into_iter()
            .find(|&gid| gid != egid && !groups.contains(&gid))
    }

    #[test]
    fn restore_tolerates_eperm_on_unprivileged_gid_mismatch_only() {
        // SAFETY: geteuid and getegid have no preconditions and cannot fail.
        let (euid, egid) = unsafe { (libc::geteuid(), libc::getegid()) };
        if euid == 0 {
            return;
        }
        let Some(other_gid) = foreign_gid() else {
            return;
        };
        let root = tempfile::tempdir().unwrap();
        let backups = root.path().join("backups");
        let dir = backups.join("1");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("0"), b"original").unwrap();
        let sha256 = hex::encode(Sha256::digest(b"original"));
        let dest = root.path().join("dest");

        let gid_only = Backup {
            file: PathBuf::from("1/0"),
            sha256: sha256.clone(),
            mode: Some(0o600),
            owner: Some((euid, other_gid)),
            modified: None,
            xattrs: Vec::new(),
        };
        gid_only.restore(&backups, &dest).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"original");
        assert_eq!(std::fs::metadata(&dest).unwrap().uid(), euid);

        let uid_mismatch = Backup {
            file: PathBuf::from("1/0"),
            sha256,
            mode: Some(0o600),
            owner: Some((0, egid)),
            modified: None,
            xattrs: Vec::new(),
        };
        let err = uid_mismatch.restore(&backups, &dest).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EPERM), "{err}");
    }
}
