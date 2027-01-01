//! Content-addressed local image cache (`~/.cua/images`, or `$CUA_HOME/images`).
//!
//! ```text
//! ~/.cua/images/
//!   blobs/sha256/<hex>                 verified registry blobs (layers, configs)
//!   disks/<manifest-hex>/disk.qcow2    extracted containerDisk disks
//!   disks/<manifest-hex>/admission.json the check that admitted the disk
//!   rootfs/<manifest-hex>/             unpacked rootfs trees
//!   refs/<registry>/<repo>/<tag>.json  last resolved digest per tag (informational)
//! ```

#[cfg(unix)]
use std::fs::TryLockError;
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::digest::hex_of;
use crate::error::{ImageError, Result};
use crate::manifest::Descriptor;

#[derive(Clone, Debug)]
pub struct ImageCache {
    root: PathBuf,
}

impl Default for ImageCache {
    fn default() -> Self {
        Self::new(cua_vmm::host::cua_home().join("images"))
    }
}

impl ImageCache {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn hex(digest: &str) -> Result<&str> {
        hex_of(digest).ok_or_else(|| ImageError::Registry(format!("unsupported digest '{digest}'")))
    }

    pub fn blob_path(&self, digest: &str) -> Result<PathBuf> {
        Ok(self
            .root
            .join("blobs")
            .join("sha256")
            .join(Self::hex(digest)?))
    }

    /// Whether the blob `desc` describes is here, whole: one cut short (by a
    /// power cut, a full disk) is not, and is downloaded again.
    pub fn has_blob(&self, desc: &Descriptor) -> bool {
        self.blob_path(&desc.digest)
            .is_ok_and(|p| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() == desc.size))
    }

    /// [`ImageCache::has_blob`], for a blob about to be used: marked, so the
    /// cache cleanup keeps it. Looked at again after the mark: the cleanup
    /// moves a blob away before it looks at its mark once more, so one of the
    /// two sees the other.
    pub fn reuse_blob(&self, desc: &Descriptor) -> bool {
        self.has_blob(desc)
            && self.blob_path(&desc.digest).is_ok_and(|p| {
                cua_vmm::disk::mark_used(&p);
                self.has_blob(desc)
            })
    }

    /// [`ImageCache::reuse_blob`], its content checked against the digest too,
    /// for a blob about to be unpacked and kept as the image: it was right
    /// when it was downloaded, but a power cut may have left zeros in it. One
    /// that is wrong is removed.
    pub async fn has_intact_blob(&self, desc: &Descriptor) -> Result<bool> {
        if !self.reuse_blob(desc) {
            return Ok(false);
        }
        let path = self.blob_path(&desc.digest)?;
        let blob = path.clone();
        let (actual, _) = tokio::task::spawn_blocking(move || crate::digest::sha256_file(&blob))
            .await
            .map_err(|e| ImageError::Registry(e.to_string()))??;
        if actual == desc.digest {
            return Ok(true);
        }
        tracing::warn!(blob = %path.display(), "removing a damaged blob from the image cache");
        match std::fs::remove_file(&path) {
            // Another pull that found it damaged was first.
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(false),
        }
    }

    pub fn disk_dir(&self, manifest_digest: &str) -> Result<PathBuf> {
        Ok(self.root.join("disks").join(Self::hex(manifest_digest)?))
    }

    pub fn rootfs_dir(&self, manifest_digest: &str) -> Result<PathBuf> {
        Ok(self.root.join("rootfs").join(Self::hex(manifest_digest)?))
    }

    /// Record `reference → digest` for inspection (`cua image ls`).
    pub fn record_ref(&self, reference: &str, digest: &str) -> Result<()> {
        let safe: String = reference
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || "._-".contains(c) {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let dir = self.root.join("refs");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join(format!("{safe}.json")),
            serde_json::to_vec_pretty(
                &serde_json::json!({ "reference": reference, "digest": digest }),
            )?,
        )?;
        Ok(())
    }

    /// All recorded references.
    pub fn refs(&self) -> Vec<(String, String)> {
        let Ok(rd) = std::fs::read_dir(self.root.join("refs")) else {
            return vec![];
        };
        rd.flatten()
            .filter_map(|e| {
                let v: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok()?;
                Some((
                    v.get("reference")?.as_str()?.to_string(),
                    v.get("digest")?.as_str()?.to_string(),
                ))
            })
            .collect()
    }
}

/// How long a lock file that says nothing about its holder is honoured.
pub const LOCK_STALE: Duration = Duration::from_secs(6 * 3600);

/// An exclusive cross-process lock file, removed on drop.
///
/// The OS holds the lock for as long as the file is open, so it ends with its
/// process, however that ends: a killed pull never blocks the next one, and a
/// long one is never taken for dead. The file's content says that its holder
/// works this way; an empty one was left by a cua that locked by the file's
/// existence alone, and counts as held until it is `stale`.
pub struct CacheLock {
    path: PathBuf,
    /// `None` once dropped.
    file: Option<File>,
}

/// Opens lock file `path` (with `make`, making it) and takes its lock; also
/// says whether the file is new. `None` while another holds it.
#[cfg(unix)]
fn open_locked(path: &Path, make: bool) -> io::Result<Option<(File, bool)>> {
    let mut o = OpenOptions::new();
    o.read(true).write(true);
    let made = match make {
        true => o.clone().create_new(true).open(path),
        false => Err(ErrorKind::AlreadyExists.into()),
    };
    let (file, new) = match made {
        Ok(f) => {
            // Held a moment at most, by one that looks at the empty file.
            f.lock()?;
            (f, true)
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            let f = match o.open(path) {
                Ok(f) => f,
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e),
            };
            match f.try_lock() {
                Ok(()) => (f, false),
                Err(TryLockError::WouldBlock) => return Ok(None),
                Err(TryLockError::Error(e)) => return Err(e),
            }
        }
        Err(e) => return Err(e),
    };
    // Its last holder may have removed it since it was opened: a lock on a
    // file that is not at `path` any more keeps nobody out.
    Ok(is_at(&file, path).then_some((file, new)))
}

/// Whether `path` is the file opened as `file`.
#[cfg(unix)]
fn is_at(file: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    match (file.metadata(), std::fs::symlink_metadata(path)) {
        (Ok(a), Ok(b)) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
        _ => false,
    }
}

/// Opens lock file `path` (with `make`, making it) for this process alone;
/// also says whether the file is new. `None` while another has it open.
#[cfg(windows)]
fn open_locked(path: &Path, make: bool) -> io::Result<Option<(File, bool)>> {
    use std::os::windows::fs::OpenOptionsExt as _;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let mut o = OpenOptions::new();
    // Shared with nobody: nobody else opens, removes or renames it.
    o.read(true).write(true).share_mode(0);
    let made = match make {
        true => o.clone().create_new(true).open(path),
        false => Err(ErrorKind::AlreadyExists.into()),
    };
    let opened = match made {
        Err(e) if e.kind() == ErrorKind::AlreadyExists => o.open(path).map(|f| (f, false)),
        other => other.map(|f| (f, true)),
    };
    match opened {
        Ok(found) => Ok(Some(found)),
        Err(e)
            if e.kind() == ErrorKind::NotFound
                || e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Whether locked `file` was left by a cua that locks by existence, and may
/// still be at work.
fn held_by_existence(file: &File, stale: Duration) -> io::Result<bool> {
    let m = file.metadata()?;
    let age = m.modified()?.elapsed().unwrap_or_default();
    Ok(m.len() == 0 && age <= stale)
}

impl CacheLock {
    /// Acquire `path`, waiting while another process holds it. Returns `None`
    /// when `done()` becomes true while waiting (the other process finished
    /// the work).
    pub async fn acquire(
        path: &Path,
        done: impl Fn() -> bool,
        stale: Duration,
    ) -> Result<Option<Self>> {
        loop {
            if let Some(lock) = Self::try_acquire(path, stale)? {
                return Ok(Some(lock));
            }
            if done() {
                return Ok(None);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// Acquire `path` if nobody holds it.
    pub fn try_acquire(path: &Path, stale: Duration) -> Result<Option<Self>> {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p)?;
        }
        let Some((mut file, new)) = open_locked(path, true)? else {
            return Ok(None);
        };
        if !new && held_by_existence(&file, stale)? {
            return Ok(None);
        }
        if file.metadata()?.len() == 0 {
            writeln!(file, "locked while open by pid {}", std::process::id())?;
        }
        Ok(Some(Self {
            path: path.to_path_buf(),
            file: Some(file),
        }))
    }

    /// Whether somebody holds `path` (also when that cannot be told).
    pub fn held(path: &Path, stale: Duration) -> bool {
        match open_locked(path, false) {
            Ok(Some((file, _))) => held_by_existence(&file, stale).unwrap_or(true),
            Ok(None) => path.exists(),
            Err(_) => true,
        }
    }
}

impl Drop for CacheLock {
    fn drop(&mut self) {
        // Removed before it is unlocked, or one that waits would take a lock
        // on a file about to go. Not when the file there is another's (the
        // cache was cleared meanwhile).
        #[cfg(unix)]
        if self.file.as_ref().is_some_and(|f| is_at(f, &self.path)) {
            let _ = std::fs::remove_file(&self.path);
        }
        drop(self.file.take());
        // An open file cannot go here; one that somebody took since stays.
        #[cfg(windows)]
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const D: &str = "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    #[test]
    fn paths_are_content_addressed() {
        let c = ImageCache::new("/c");
        assert_eq!(
            c.blob_path(D).unwrap(),
            Path::new(&format!("/c/blobs/sha256/{}", &D[7..]))
        );
        assert!(c.blob_path("md5:abc").is_err());
        assert!(c.disk_dir(D).unwrap().starts_with("/c/disks"));
    }

    #[test]
    fn refs_round_trip() {
        let d = tempfile::tempdir().unwrap();
        let c = ImageCache::new(d.path());
        c.record_ref("ghcr.io/trycua/x:1", D).unwrap();
        assert_eq!(
            c.refs(),
            vec![("ghcr.io/trycua/x:1".to_string(), D.to_string())]
        );
    }

    #[tokio::test]
    async fn lock_is_exclusive_and_released() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x.lock");
        let l = CacheLock::acquire(&p, || false, Duration::from_secs(60))
            .await
            .unwrap()
            .unwrap();
        // A second waiter sees the work finished and returns None.
        assert!(
            CacheLock::acquire(&p, || true, Duration::from_secs(60))
                .await
                .unwrap()
                .is_none()
        );
        drop(l);
        assert!(!p.exists());
        // Stale locks are broken.
        std::fs::write(&p, b"").unwrap();
        assert!(
            CacheLock::acquire(&p, || false, Duration::ZERO)
                .await
                .unwrap()
                .is_some()
        );
    }

    /// A pull that was killed left its lock file, and every later pull of the
    /// image waited hours for nobody.
    #[tokio::test]
    async fn a_lock_ends_with_its_holder() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x.lock");
        let hours = Duration::from_secs(6 * 3600);
        let l = CacheLock::acquire(&p, || false, hours).await.unwrap();
        // As a kill does: closed, and not removed.
        let mut l = std::mem::ManuallyDrop::new(l.unwrap());
        assert!(CacheLock::held(&p, hours));
        drop(l.file.take());
        assert!(p.exists() && !CacheLock::held(&p, hours));
        let next = CacheLock::acquire(&p, || false, hours);
        let next = tokio::time::timeout(Duration::from_secs(5), next).await;
        assert!(next.expect("waits for nobody").unwrap().is_some());
    }

    /// A holder still at work is not broken into, whatever the file's age; a
    /// file of an older cua counts until it is stale.
    #[tokio::test]
    async fn a_lock_does_not_wear_out() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x.lock");
        let old = std::time::SystemTime::now() - Duration::from_secs(7 * 3600);
        let hours = Duration::from_secs(6 * 3600);
        let l = CacheLock::acquire(&p, || false, hours).await.unwrap();
        l.as_ref()
            .unwrap()
            .file
            .as_ref()
            .unwrap()
            .set_modified(old)
            .unwrap();
        let second = CacheLock::acquire(&p, || false, hours);
        let second = tokio::time::timeout(Duration::from_secs(1), second).await;
        assert!(second.is_err(), "the holder is still at work");
        drop(l);
        std::fs::write(&p, b"").unwrap();
        assert!(CacheLock::held(&p, hours));
        assert!(CacheLock::try_acquire(&p, hours).unwrap().is_none());
        assert!(!CacheLock::held(&p, Duration::ZERO));
        assert!(
            CacheLock::try_acquire(&p, Duration::ZERO)
                .unwrap()
                .is_some()
        );
        assert!(!p.exists());
        assert!(!CacheLock::held(&p, hours));
    }

    #[test]
    fn many_threads_take_the_lock_in_turn() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x.lock");
        let inside = std::sync::atomic::AtomicU32::new(0);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    use std::sync::atomic::Ordering::SeqCst;
                    let mut turns = 0;
                    while turns < 100 {
                        let Some(l) = CacheLock::try_acquire(&p, LOCK_STALE).unwrap() else {
                            std::thread::yield_now();
                            continue;
                        };
                        assert_eq!(inside.fetch_add(1, SeqCst), 0);
                        std::thread::yield_now();
                        inside.fetch_sub(1, SeqCst);
                        drop(l);
                        turns += 1;
                    }
                });
            }
        });
        assert!(!p.exists());
    }
}
