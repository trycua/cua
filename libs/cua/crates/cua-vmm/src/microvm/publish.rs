//! How this backend puts files and directories in place, so that neither a
//! power loss nor another writer leaves a broken one behind.
//!
//! Everything is written to a hidden sibling with a name of its own
//! ([`Staged`]), put on disk, and only then renamed to where it is looked
//! for. Files an older cua published without syncing them may still be cut
//! off, so the ones a VM starts from are also checked against what they
//! should be: an image against the size its completion marker recorded
//! ([`Marker`]) or its own superblock ([`fs_bytes`]), a download against its
//! pinned SHA-256 ([`is_pinned`]).

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::{Result, VmmError};
use crate::host;

/// What tells a staged name from the others (and carries the process id).
const STAGED: &str = ".partial-";

/// A file or directory being written next to where it will be, under a name
/// no other writer has. Removed when dropped without [`Staged::publish`].
pub struct Staged(PathBuf);

impl Staged {
    /// A place to write the file that becomes `dest`. Nothing is there yet.
    pub fn file(dest: &Path) -> Self {
        // The whole name, not `with_extension`: `a.b` and `a.c` are two
        // checkpoints, and must not share one.
        let name = dest.file_name().unwrap_or_default().to_string_lossy();
        Self(dest.with_file_name(format!(".{name}{STAGED}{}", host::unique_suffix())))
    }

    /// An empty directory that becomes `dest`.
    pub fn dir(dest: &Path) -> std::io::Result<Self> {
        let staged = Self::file(dest);
        std::fs::create_dir_all(&staged.0)?;
        Ok(staged)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// Moves the finished file or directory to `dest`, durably. A file
    /// replaces the one there; a directory with something in it does not.
    /// Blocks until the contents are on disk.
    pub fn publish(self, dest: &Path) -> std::io::Result<()> {
        if self.0.is_dir() {
            sync_dir(&self.0)?;
            std::fs::rename(&self.0, dest)?;
            return host::sync_parent(dest);
        }
        host::publish_file(&self.0, dest)
    }

    /// [`Staged::publish`] off the async threads.
    pub async fn publish_async(self, dest: &Path) -> Result<()> {
        let dest = dest.to_path_buf();
        blocking(move || Ok(self.publish(&dest)?)).await
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        // Published (or never written): nothing is there.
        match std::fs::symlink_metadata(&self.0) {
            Ok(m) if m.is_dir() => drop(std::fs::remove_dir_all(&self.0)),
            Ok(_) => drop(std::fs::remove_file(&self.0)),
            Err(_) => {}
        }
    }
}

/// Runs `f` on a blocking thread.
pub async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| VmmError::other(e.to_string()))?
}

/// Puts the files in `dir` (and below) on disk.
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let kind = e.file_type()?;
        if kind.is_dir() {
            sync_dir(&e.path())?;
        } else if kind.is_file() {
            host::sync_file(&e.path())?;
        }
    }
    // Their names too.
    host::sync_parent(&dir.join("_"))
}

/// Removes what processes that are gone left staged in `dir`.
pub fn sweep(dir: &Path) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let owner = name
            .strip_prefix('.')
            .and_then(|n| n.rsplit_once(STAGED))
            .and_then(|(_, suffix)| suffix.split('.').next()?.parse::<u32>().ok());
        if owner.is_some_and(|pid| !host::pid_alive(pid)) {
            // Removed as an abandoned `Staged` is.
            drop(Staged(e.path()));
        }
    }
}

/// An image's completion marker: what it was built from, and its size.
#[derive(Debug, PartialEq, Eq)]
pub struct Marker {
    pub id: String,
    /// `None`: written by an older cua, which recorded none.
    pub size: Option<u64>,
}

impl Marker {
    /// Records that `image`, already published, is complete.
    pub fn write(marker: &Path, id: &str, image: &Path) -> std::io::Result<()> {
        let size = std::fs::metadata(image)?.len();
        host::write_durable(marker, format!("{id}\n{size}\n").as_bytes())
    }

    pub fn read(marker: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(marker).ok()?;
        let mut lines = text.lines();
        let id = lines.next().unwrap_or_default().to_string();
        let size = match lines.next() {
            Some(n) => Some(n.parse().ok()?),
            None => None,
        };
        Some(Self { id, size })
    }
}

/// The bytes the filesystem image `path` (ext4 or squashfs) says it takes,
/// from its superblock. `None`: it has none.
pub fn fs_bytes(path: &Path) -> Option<u64> {
    use std::io::Read;
    let mut head = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(2048)
        .read_to_end(&mut head)
        .ok()?;
    if head.starts_with(b"hsqs") {
        return Some(u64::from_le_bytes(head.get(40..48)?.try_into().ok()?));
    }
    let (blocks, block) = cua_microvm_init::ext4_size(head.get(1024..)?)?;
    blocks.checked_mul(block)
}

/// Whether the filesystem image `path` is all there: of `size` bytes when
/// that is known, and never shorter than its superblock says.
pub fn is_whole(path: &Path, size: Option<u64>) -> bool {
    let Ok(m) = std::fs::metadata(path) else {
        return false;
    };
    size.is_none_or(|s| s == m.len()) && fs_bytes(path).is_some_and(|n| n > 0 && n <= m.len())
}

/// Whether `path` is the file pinned by `sha256`. It is hashed once: a
/// marker next to it then says so, for as long as it keeps its size.
pub fn is_pinned(path: &Path, sha256: &str) -> bool {
    let Ok(size) = std::fs::metadata(path).map(|m| m.len()) else {
        return false;
    };
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let marker = path.with_file_name(format!(".{name}.verified"));
    if Marker::read(&marker).is_some_and(|m| m.id == sha256 && m.size == Some(size)) {
        return true;
    }
    let hash = || -> std::io::Result<String> {
        let mut h = Sha256::new();
        std::io::copy(&mut std::fs::File::open(path)?, &mut h)?;
        Ok(format!("{:x}", h.finalize()))
    };
    if hash().ok().as_deref() != Some(sha256) {
        return false;
    }
    // An older cua did not sync it: the marker must not outlive it.
    if host::sync_file(path).is_ok() {
        let _ = Marker::write(&marker, sha256, path);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let mut n: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        n.sort();
        n
    }

    #[test]
    fn names_that_differ_in_their_extension_never_share_a_staged_one() {
        let d = tempfile::tempdir().unwrap();
        let (b, c) = (d.path().join("a.b"), d.path().join("a.c"));
        let staged = [&b, &c, &b].map(|p| Staged::dir(p).unwrap());
        assert_eq!(names(d.path()).len(), 3);
        for (i, s) in staged.iter().enumerate() {
            std::fs::write(s.path().join("n"), i.to_string()).unwrap();
        }
        let [first, second, third] = staged;
        first.publish(&b).unwrap();
        second.publish(&c).unwrap();
        assert_eq!(std::fs::read(b.join("n")).unwrap(), b"0");
        assert_eq!(std::fs::read(c.join("n")).unwrap(), b"1");
        // A directory never replaces one that has something in it, and what
        // could not be published is not left behind.
        assert!(third.publish(&b).is_err());
        assert_eq!(std::fs::read(b.join("n")).unwrap(), b"0");
        assert_eq!(names(d.path()), ["a.b", "a.c"]);
    }

    #[test]
    fn a_staged_file_is_published_or_removed() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("image");
        let s = Staged::file(&out);
        std::fs::write(s.path(), b"half").unwrap();
        drop(s);
        assert!(names(d.path()).is_empty());
        std::fs::write(&out, b"old").unwrap();
        let s = Staged::file(&out);
        std::fs::write(s.path(), b"new").unwrap();
        s.publish(&out).unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"new");
        assert_eq!(names(d.path()), ["image"]);
    }

    #[cfg(unix)]
    #[test]
    fn only_what_dead_processes_left_is_swept() {
        let d = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let left = d.path().join(format!(".a.b{STAGED}{dead}.0.00"));
        std::fs::create_dir(&left).unwrap();
        std::fs::write(left.join("mem"), b"x").unwrap();
        let live = Staged::dir(&d.path().join("a.b")).unwrap();
        for other in ["a.b", ".hidden", ".x.partial-"] {
            std::fs::write(d.path().join(other), b"x").unwrap();
        }
        sweep(d.path());
        assert!(!left.exists());
        assert!(live.path().exists());
        assert_eq!(names(d.path()).len(), 4);
    }

    #[test]
    fn a_pinned_file_is_hashed_once_and_a_cut_off_one_refused() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("vmlinux-6.1");
        let sha = format!("{:x}", Sha256::digest(b"kernel"));
        assert!(!is_pinned(&f, &sha));
        std::fs::write(&f, b"kern").unwrap();
        assert!(!is_pinned(&f, &sha));
        assert_eq!(names(d.path()), ["vmlinux-6.1"], "no marker for it");
        std::fs::write(&f, b"kernel").unwrap();
        assert!(is_pinned(&f, &sha));
        assert_eq!(names(d.path()), [".vmlinux-6.1.verified", "vmlinux-6.1"]);
        assert!(is_pinned(&f, &sha));
        // Cut off after it was verified, and a new pin.
        assert!(!is_pinned(&f, "another"));
        std::fs::write(&f, b"").unwrap();
        assert!(!is_pinned(&f, &sha));
    }
}
