//! File helpers: atomic writes that keep permissions and symlinks,
//! compare-and-swap replacement, cross-process locks, timestamped backups,
//! and content hashes.

use crate::{Error, Result};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a run waits for another one to finish with a file. Generous: the
/// other run may be starting several agents' CLIs. Bounded: a stuck one must
/// not hang every later run.
const LOCK_WAIT: Duration = Duration::from_secs(120);

/// An exclusive lock between processes (and threads), held until dropped. The
/// OS releases it when its holder dies, so a crash never leaves it taken.
#[derive(Debug)]
pub struct FileLock {
    _file: std::fs::File,
}

impl FileLock {
    /// Locks `path` for a whole read-modify-write. The lock is on
    /// `<path>.lock`, not on `path`, because every save replaces that file.
    /// The lock file is never deleted: another run may be waiting on it.
    pub fn acquire(path: &Path) -> Result<Self> {
        Self::acquire_within(path, LOCK_WAIT)
    }

    fn acquire_within(path: &Path, wait: Duration) -> Result<Self> {
        let mut name = path.as_os_str().to_os_string();
        name.push(".lock");
        let lock = PathBuf::from(name);
        if let Some(dir) = lock.parent() {
            std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(&lock).map_err(|e| Error::io(&lock, e))?;
        let deadline = Instant::now() + wait;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(FileLock { _file: file }),
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(Error::io(
                        path,
                        std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "another cua agent setup is still running; try again when it is done",
                        ),
                    ));
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(Error::io(&lock, e)),
            }
        }
    }
}

/// The cause of an [`Error::Io`] for a file or folder somebody else changed
/// after cua read it. Nothing was written over their change.
#[derive(Debug, thiserror::Error)]
#[error("it changed while cua was working on it and was left as it is; try again")]
struct Changed;

/// `path` changed since cua read it.
pub fn changed(path: &Path) -> Error {
    Error::io(path, std::io::Error::other(Changed))
}

/// Whether `e` is [`changed`].
pub fn is_changed(e: &Error) -> bool {
    matches!(e, Error::Io { source, .. } if source.get_ref().is_some_and(|s| s.is::<Changed>()))
}

/// How often an edit is worked out again when its file keeps changing.
const EDIT_ATTEMPTS: usize = 8;

/// Runs `edit`, which reads a file, works out its new text and
/// [`replace`]s it, again from the start each time the file [`changed`] in
/// between. Gives up with that error when it never holds still.
pub fn retry_changed<T>(mut edit: impl FnMut() -> Result<T>) -> Result<T> {
    for _ in 1..EDIT_ATTEMPTS {
        match edit() {
            Err(e) if is_changed(&e) => std::thread::sleep(Duration::from_millis(20)),
            r => return r,
        }
    }
    edit()
}

/// The bytes of `path`, `None` when it does not exist.
pub fn read_existing(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io(path, e)),
    }
}

/// Fails with [`changed`] unless `path` still holds `seen` (`None`: does not
/// exist).
pub fn ensure_unchanged(path: &Path, seen: Option<&[u8]>) -> Result<()> {
    step("check").map_err(|e| Error::io(path, e))?;
    if read_existing(path)?.as_deref() == seen {
        Ok(())
    } else {
        Err(changed(path))
    }
}

/// A point where tests change files or fail, as another program or a full
/// disk would.
#[cfg(not(test))]
pub fn step(_name: &str) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
pub use steps::step;

#[cfg(test)]
pub mod steps {
    use std::cell::RefCell;

    type Hook = Box<dyn FnMut(&str) -> std::io::Result<()>>;
    thread_local!(static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) });

    pub fn step(name: &str) -> std::io::Result<()> {
        HOOK.with_borrow_mut(|h| h.as_mut().map_or(Ok(()), |h| h(name)))
    }

    /// Runs `f` with `hook` called at every step on this thread.
    pub fn with<T>(
        hook: impl FnMut(&str) -> std::io::Result<()> + 'static,
        f: impl FnOnce() -> T,
    ) -> T {
        HOOK.set(Some(Box::new(hook)));
        let out = f();
        HOOK.set(None);
        out
    }
}

/// The file a write to `path` must land in: a symlinked config (dotfile
/// managers) is updated through the link instead of being replaced by a
/// regular file.
pub fn write_target(path: &Path) -> PathBuf {
    let mut p = path.to_path_buf();
    // Bounded: a symlink loop must not spin.
    for _ in 0..16 {
        match std::fs::read_link(&p) {
            Ok(t) => {
                p = if t.is_absolute() {
                    t
                } else {
                    p.parent().map(|d| d.join(&t)).unwrap_or(t)
                };
            }
            Err(_) => break,
        }
    }
    p
}

/// Creates a file that did not exist, named `base` or `base-1`, `base-2` and so on.
/// Nothing already at a name is opened, and a symlink there is not followed.
/// Owner-only on Unix from the start (configs can hold secrets); Windows
/// keeps the default ACL.
pub(crate) fn create_private(base: &Path) -> std::io::Result<(std::fs::File, PathBuf)> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut path = base.to_path_buf();
    let mut n = 0;
    loop {
        match opts.open(&path) {
            Ok(f) => return Ok((f, path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 1000 => {
                n += 1;
                let mut name = base.as_os_str().to_os_string();
                name.push(format!("-{n}"));
                path = name.into();
            }
            Err(e) => return Err(e),
        }
    }
}

/// Writes `bytes` to `path` atomically: an owner-only temporary file in the
/// same directory, given the old file's permissions (a new file stays 0600 on
/// Unix), flushed, then renamed over the target.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    write_checked(path, bytes, |_| Ok(()))
}

/// [`atomic_write`] over the version of `path` whose contents were `seen`
/// (`None`: it did not exist). Fails with [`changed`], writing nothing, when
/// the file is not that one any more. The check is the last thing before the
/// rename, after the new contents are on disk.
pub fn replace(path: &Path, seen: Option<&[u8]>, bytes: &[u8]) -> Result<()> {
    write_checked(path, bytes, |target| {
        ensure_unchanged(path, seen)?;
        // A symlink pointed elsewhere meanwhile, at a file with equal contents.
        if write_target(path) != target {
            return Err(changed(path));
        }
        Ok(())
    })
}

fn write_checked(path: &Path, bytes: &[u8], check: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    use std::io::Write;
    let target = write_target(path);
    let dir = target
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
    let old_perms = std::fs::metadata(&target).ok().map(|m| m.permissions());
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "config".into());
    let tmp = dir.join(format!(".{name}.cua-tmp-{}", std::process::id()));
    let (mut f, tmp) = create_private(&tmp).map_err(|e| Error::io(&target, e))?;
    let res = (|| {
        f.write_all(bytes)?;
        if let Some(p) = old_perms {
            f.set_permissions(p)?;
        }
        f.sync_all()?;
        drop(f);
        Ok(())
    })()
    .map_err(|e| Error::io(&target, e))
    .and_then(|()| check(&target))
    .and_then(|()| std::fs::rename(&tmp, &target).map_err(|e| Error::io(&target, e)));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// The start of the file name of every backup of `target`.
fn backup_prefix(target: &Path) -> String {
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    format!("{name}.cua-backup-")
}

/// Copies `path` to `<path>.cua-backup-<UTC timestamp>` (owner-only on Unix)
/// and returns the backup path. `None` when `path` does not exist.
pub fn backup(path: &Path) -> Result<Option<PathBuf>> {
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
    backup_as(path, &stamp.to_string())
}

fn backup_as(path: &Path, stamp: &str) -> Result<Option<PathBuf>> {
    use std::io::Write;
    let target = write_target(path);
    let bytes = match std::fs::read(&target) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io(&target, e)),
    };
    let base = target.with_file_name(format!("{}{stamp}", backup_prefix(&target)));
    let (mut f, dest) = create_private(&base).map_err(|e| Error::io(&base, e))?;
    if let Err(e) = f.write_all(&bytes).and_then(|()| f.sync_all()) {
        drop(f);
        let _ = std::fs::remove_file(&dest);
        return Err(Error::io(&dest, e));
    }
    Ok(Some(dest))
}

/// Whether `recorded` is a backup of the file a write to `path` lands in: a
/// regular file (not a symlink) next to it, under a backup name. False once
/// the backup was deleted, or a symlinked config points at another file.
pub fn is_backup_of(path: &Path, recorded: &Path) -> bool {
    let target = write_target(path);
    recorded.parent() == target.parent()
        && recorded
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with(&backup_prefix(&target)))
        && std::fs::symlink_metadata(recorded).is_ok_and(|m| m.is_file())
}

/// SHA-256 of bytes, hex.
pub fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// SHA-256 over a directory tree (relative paths and contents, sorted).
/// `None` when `dir` is missing. A symlink counts by where it points, and
/// what cannot be read counts by its name: a folder holding either is not
/// the one cua installed, so it is never deleted as if it were.
pub fn hash_dir(dir: &Path) -> Option<String> {
    if !dir.is_dir() {
        return None;
    }
    let mut files = Vec::new();
    collect(dir, dir, &mut files, 0);
    files.sort();
    let mut h = Sha256::new();
    for (rel, bytes) in files {
        h.update(rel.as_bytes());
        h.update([0]);
        h.update(sha256(&bytes).as_bytes());
        h.update([0]);
    }
    Some(hex::encode(h.finalize()))
}

fn collect(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>, depth: usize) {
    let rel = |p: &Path, kind: &str| {
        let rel = p
            .strip_prefix(root)
            .unwrap_or(p)
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_string())
            .collect::<Vec<_>>()
            .join("/");
        // Never the name of a regular file: `kind` follows a NUL.
        match kind {
            "" => rel,
            _ => format!("{rel}\0{kind}"),
        }
    };
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) if depth <= 16 => rd,
        _ => {
            out.push((rel(dir, "unread"), vec![]));
            return;
        }
    };
    for e in rd.flatten() {
        let p = e.path();
        match e.file_type() {
            Ok(ft) if ft.is_dir() => collect(root, &p, out, depth + 1),
            Ok(ft) if ft.is_symlink() => {
                let to = std::fs::read_link(&p).unwrap_or_default();
                out.push((
                    rel(&p, "symlink"),
                    to.to_string_lossy().into_owned().into_bytes(),
                ));
            }
            Ok(ft) if ft.is_file() => match std::fs::read(&p) {
                Ok(bytes) => out.push((rel(&p, ""), bytes)),
                Err(_) => out.push((rel(&p, "unread"), vec![])),
            },
            _ => out.push((rel(&p, "other"), vec![])),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_keeps_mode_and_follows_symlinks() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("real.json");
        std::fs::write(&real, "{}").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).unwrap();
            let link = d.path().join("link.json");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            atomic_write(&link, b"{\"a\":1}").unwrap();
            assert!(
                std::fs::symlink_metadata(&link)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(std::fs::read_to_string(&real).unwrap(), "{\"a\":1}");
            let mode = std::fs::metadata(&real).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o640);
        }
        let fresh = d.path().join("sub/new.json");
        atomic_write(&fresh, b"x").unwrap();
        assert_eq!(std::fs::read(&fresh).unwrap(), b"x");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&fresh).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // No temp files left behind.
        let names: Vec<_> = std::fs::read_dir(d.path().join("sub"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(names.len(), 1);
    }

    #[test]
    fn replace_writes_only_over_what_was_read() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("c.json");
        // Expected missing, and it is.
        replace(&f, None, b"1").unwrap();
        // Expected missing or older, and it is not: theirs stays.
        for seen in [None, Some(b"0".as_slice())] {
            let e = replace(&f, seen, b"2").unwrap_err();
            assert!(is_changed(&e), "{e}");
            assert_eq!(std::fs::read(&f).unwrap(), b"1");
        }
        replace(&f, Some(b"1"), b"2").unwrap();
        assert_eq!(std::fs::read(&f).unwrap(), b"2");
        // Deleted meanwhile: not brought back.
        std::fs::remove_file(&f).unwrap();
        assert!(is_changed(&replace(&f, Some(b"2"), b"3").unwrap_err()));
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
        // Other failures are not mistaken for it.
        assert!(!is_changed(&Error::io(
            &f,
            std::io::Error::other("something else")
        )));
    }

    #[test]
    fn retrying_stops_when_a_file_never_holds_still() {
        let mut runs = 0;
        let r: Result<()> = retry_changed(|| {
            runs += 1;
            Err(changed(Path::new("c.json")))
        });
        assert!(is_changed(&r.unwrap_err()));
        assert_eq!(runs, EDIT_ATTEMPTS);
    }

    #[test]
    fn a_lock_is_exclusive_until_dropped() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("sub/state.json");
        let held = FileLock::acquire(&f).unwrap();
        let e = FileLock::acquire_within(&f, Duration::from_millis(60)).unwrap_err();
        assert!(e.to_string().contains("still running"), "{e}");
        drop(held);
        FileLock::acquire_within(&f, Duration::from_millis(60)).unwrap();
        assert!(!f.exists());
    }

    #[test]
    fn backups_are_unique_and_skip_missing_files() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("c.toml");
        assert!(backup(&f).unwrap().is_none());
        std::fs::write(&f, "a = 1").unwrap();
        let b1 = backup(&f).unwrap().unwrap();
        let b2 = backup(&f).unwrap().unwrap();
        assert_ne!(b1, b2);
        assert_eq!(std::fs::read_to_string(b1).unwrap(), "a = 1");
    }

    #[test]
    fn a_recorded_backup_must_be_a_file_next_to_the_config() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("c.toml");
        std::fs::write(&f, "a = 1").unwrap();
        let b = backup(&f).unwrap().unwrap();
        assert!(is_backup_of(&f, &b));
        assert!(!is_backup_of(&f, &f));
        assert!(!is_backup_of(&d.path().join("other.toml"), &b));
        std::fs::remove_file(&b).unwrap();
        assert!(!is_backup_of(&f, &b));
        std::fs::create_dir(&b).unwrap();
        assert!(!is_backup_of(&f, &b));
    }

    #[cfg(unix)]
    #[test]
    fn backups_are_private_and_never_written_through_a_symlink() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("c.toml");
        std::fs::write(&f, "token = 1").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        // One link dangles, the other points at a file.
        let missing = d.path().join("missing");
        let victim = d.path().join("victim");
        std::fs::write(&victim, "keep").unwrap();
        symlink(&missing, d.path().join("c.toml.cua-backup-T")).unwrap();
        symlink(&victim, d.path().join("c.toml.cua-backup-T-1")).unwrap();

        let b = backup_as(&f, "T").unwrap().unwrap();
        assert_eq!(b, d.path().join("c.toml.cua-backup-T-2"));
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "token = 1");
        let mode = std::fs::metadata(&b).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(!missing.exists());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_does_not_follow_a_symlink_at_its_temporary_name() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("c.toml");
        let victim = d.path().join("victim");
        std::fs::write(&victim, "keep").unwrap();
        let tmp = d
            .path()
            .join(format!(".c.toml.cua-tmp-{}", std::process::id()));
        std::os::unix::fs::symlink(&victim, &tmp).unwrap();
        atomic_write(&f, b"a = 1").unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        assert!(std::fs::symlink_metadata(&f).unwrap().is_file());
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "a = 1");
    }

    #[test]
    fn dir_hash_changes_with_content() {
        let d = tempfile::tempdir().unwrap();
        assert!(hash_dir(&d.path().join("none")).is_none());
        std::fs::create_dir_all(d.path().join("s/r")).unwrap();
        std::fs::write(d.path().join("s/SKILL.md"), "a").unwrap();
        let h1 = hash_dir(&d.path().join("s")).unwrap();
        std::fs::write(d.path().join("s/r/x.md"), "b").unwrap();
        let h2 = hash_dir(&d.path().join("s")).unwrap();
        assert_ne!(h1, h2);
    }
}

#[cfg(all(test, unix))]
mod hash_tests {
    use super::*;

    /// A link the user put in a skill folder is an edit: the folder is not
    /// deleted as unedited.
    #[test]
    fn a_link_in_a_folder_changes_its_hash() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("SKILL.md"), "x").unwrap();
        let before = hash_dir(d.path());
        let link = d.path().join("notes");
        std::os::unix::fs::symlink("/one", &link).unwrap();
        let one = hash_dir(d.path());
        assert_ne!(before, one);
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("/two", &link).unwrap();
        assert_ne!(one, hash_dir(d.path()));
        std::fs::remove_file(&link).unwrap();
        assert_eq!(before, hash_dir(d.path()));
    }
}
