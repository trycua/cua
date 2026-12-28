//! Small file helpers: atomic writes and owner-only permissions.

use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Writes `bytes` to `path` through a temporary file and a rename.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write_through_rename(path, bytes, true)
}

/// Like [`write_atomic`] without flushing to disk first. For best-effort
/// files on the capture path, where a full sync (`F_FULLFSYNC` on macOS)
/// costs tens of milliseconds on the caller's thread.
pub fn write_replace(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write_through_rename(path, bytes, false)
}

/// The temporary file is this write's own: a unique name, created
/// exclusively and readable by the owner only from the start. So concurrent
/// writers (threads or processes) never share one, and a planted symlink is
/// never followed.
fn write_through_rename(path: &Path, bytes: &[u8], sync: bool) -> std::io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tmp = dir.join(format!(
        ".{}.{}-{nanos:x}-{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
    ));
    let mut f = create_new_private(&tmp)?;
    let written = f.write_all(bytes);
    if sync && written.is_ok() {
        f.sync_all().ok();
    }
    drop(f);
    written
        .and_then(|()| std::fs::rename(&tmp, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
}

/// Creates `path`, which must not exist (not even as a symlink), for its
/// owner only.
fn create_new_private(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

/// The text of `path`, when it is at most `max` bytes: these files are read
/// whole into memory, so one that grew past what Cua writes is not read.
pub fn read_text_capped(path: &Path, max: u64) -> std::io::Result<String> {
    let mut text = String::new();
    std::fs::File::open(path)?
        .take(max + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > max {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "larger than Cua ever writes it",
        ));
    }
    Ok(text)
}

/// Creates `path` with `bytes` only if it does not exist. Returns the
/// content that is there afterwards (ours, or a concurrent writer's).
pub fn create_once(path: &Path, bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    match create_new_private(path) {
        Ok(mut f) => {
            f.write_all(bytes)?;
            f.sync_all().ok();
            Ok(bytes.to_vec())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            // A concurrent creator may not have finished writing: retry a
            // few times for a complete value.
            for _ in 0..20 {
                let got = std::fs::read(path)?;
                if got.len() == bytes.len() {
                    return Ok(got);
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            std::fs::read(path)
        }
        Err(e) => Err(e),
    }
}

/// Removes `path` if it exists.
pub fn remove(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_writers_never_tear_or_fail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spool.jsonl");
        std::thread::scope(|s| {
            for t in 0..8u8 {
                let path = &path;
                s.spawn(move || {
                    for _ in 0..100 {
                        write_replace(path, &vec![b'a' + t; 32 * 1024]).unwrap();
                        let got = std::fs::read(path).unwrap();
                        assert_eq!(got.len(), 32 * 1024);
                        assert!(got.iter().all(|b| *b == got[0]), "a torn write");
                    }
                });
            }
        });
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_planted_temp_symlink_is_not_followed_and_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "keep").unwrap();
        // The one name every write of this process used to go through.
        std::os::unix::fs::symlink(
            &victim,
            dir.path()
                .join(format!(".spool.jsonl.{}.tmp", std::process::id())),
        )
        .unwrap();
        let path = dir.path().join("spool.jsonl");
        write_atomic(&path, b"events").unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "events");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
