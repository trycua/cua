//! File helpers: atomic writes that keep permissions and symlinks,
//! timestamped backups, and content hashes.

use crate::{Error, Result};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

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
fn create_private(base: &Path) -> std::io::Result<(std::fs::File, PathBuf)> {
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
        std::fs::rename(&tmp, &target)
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::io(&target, e));
    }
    Ok(())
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
/// `None` when `dir` is missing.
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
    if depth > 16 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            collect(root, &p, out, depth + 1);
        } else if ft.is_file()
            && let Ok(bytes) = std::fs::read(&p)
        {
            let rel = p
                .strip_prefix(root)
                .unwrap_or(&p)
                .components()
                .map(|c| c.as_os_str().to_string_lossy().to_string())
                .collect::<Vec<_>>()
                .join("/");
            out.push((rel, bytes));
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
