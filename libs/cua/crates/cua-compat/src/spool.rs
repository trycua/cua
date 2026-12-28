//! Uploads written straight to disk: a body never sits in memory, stops at a
//! hard size limit, and leaves nothing behind when it fails.

use axum::body::Body;
use bytes::Bytes;
use md5::Digest as _;
use sha2::Digest as _;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tempfile::{NamedTempFile, TempDir, TempPath};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const READ: usize = 256 << 10;

/// Bytes several uploads may use together.
#[derive(Debug)]
pub struct Budget {
    used: AtomicU64,
    max: u64,
}

impl Budget {
    pub fn new(max: u64, used: u64) -> Arc<Budget> {
        Arc::new(Budget {
            used: AtomicU64::new(used),
            max,
        })
    }

    pub fn room(&self) -> u64 {
        self.max.saturating_sub(self.used.load(Ordering::Acquire))
    }

    pub fn release(&self, bytes: u64) {
        let _ = self
            .used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |u| {
                Some(u.saturating_sub(bytes))
            });
    }

    fn take(&self, bytes: u64) -> bool {
        self.used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |u| {
                u.checked_add(bytes).filter(|n| *n <= self.max)
            })
            .is_ok()
    }
}

/// Bytes taken from a [`Budget`], given back on drop.
#[derive(Debug)]
struct Held {
    budget: Arc<Budget>,
    bytes: u64,
}

impl Held {
    fn grow(&mut self, bytes: u64) -> bool {
        let ok = self.budget.take(bytes);
        if ok {
            self.bytes += bytes;
        }
        ok
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.budget.release(self.bytes);
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SpoolError {
    #[error("the upload is larger than its limit")]
    TooLarge,
    #[error("the uploads together are larger than their limit")]
    OverBudget,
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// An upload being written to a private temporary file.
pub struct Spool {
    file: tokio::fs::File,
    path: TempPath,
    held: Held,
    max: u64,
    len: u64,
    md5: md5::Md5,
    sha256: sha2::Sha256,
}

/// A complete upload. Its file is removed on drop unless [`Spooled::persist`]
/// moved it.
#[derive(Debug)]
pub struct Spooled {
    path: TempPath,
    held: Held,
    pub md5: [u8; 16],
    /// Lowercase hex.
    pub sha256: String,
}

impl Spool {
    /// A new file in `dir` of at most `max` bytes, counted against `budget`.
    pub fn create(dir: &Path, max: u64, budget: Arc<Budget>) -> io::Result<Spool> {
        std::fs::create_dir_all(dir)?;
        let (file, path) = NamedTempFile::new_in(dir)?.into_parts();
        Ok(Spool {
            file: tokio::fs::File::from_std(file),
            path,
            held: Held { budget, bytes: 0 },
            max,
            len: 0,
            md5: md5::Md5::new(),
            sha256: sha2::Sha256::new(),
        })
    }

    pub async fn write(&mut self, data: &[u8]) -> Result<(), SpoolError> {
        let n = data.len() as u64;
        if self.max - self.len < n {
            return Err(SpoolError::TooLarge);
        }
        if !self.held.grow(n) {
            return Err(SpoolError::OverBudget);
        }
        self.len += n;
        self.md5.update(data);
        self.sha256.update(data);
        self.file.write_all(data).await?;
        Ok(())
    }

    /// Appends the whole file at `path`.
    pub async fn write_file(&mut self, path: &Path) -> Result<(), SpoolError> {
        let mut from = tokio::fs::File::open(path).await?;
        let mut buf = vec![0u8; READ];
        loop {
            let n = from.read(&mut buf).await?;
            if n == 0 {
                return Ok(());
            }
            self.write(&buf[..n]).await?;
        }
    }

    pub async fn finish(mut self) -> io::Result<Spooled> {
        self.file.flush().await?;
        // Closed before it is moved (Windows refuses to move an open file).
        drop(self.file.into_std().await);
        Ok(Spooled {
            path: self.path,
            held: self.held,
            md5: self.md5.finalize().into(),
            sha256: hex::encode(self.sha256.finalize()),
        })
    }
}

impl Spooled {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Moves the file to `to`, replacing what is there. Its bytes stay
    /// counted in the budget.
    pub fn persist(mut self, to: &Path) -> io::Result<()> {
        self.path.persist(to).map_err(|e| e.error)?;
        self.held.bytes = 0;
        Ok(())
    }
}

/// `file` as a response body, read as it is sent.
pub fn file_body(file: tokio::fs::File) -> Body {
    Body::from_stream(futures_util::stream::try_unfold(
        file,
        |mut file| async move {
            let mut buf = vec![0u8; READ];
            let n = file.read(&mut buf).await?;
            buf.truncate(n);
            Ok::<_, io::Error>((n > 0).then(|| (Bytes::from(buf), file)))
        },
    ))
}

/// A new directory in `parent` with a random name that only this user can
/// open, removed on drop.
pub fn private_dir(parent: &Path) -> io::Result<TempDir> {
    std::fs::create_dir_all(parent)?;
    let mut b = tempfile::Builder::new();
    b.prefix("t");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        b.permissions(std::fs::Permissions::from_mode(0o700));
    }
    b.tempdir_in(parent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_failed_or_dropped_upload_leaves_no_file_and_no_use() {
        let d = tempfile::tempdir().unwrap();
        let budget = Budget::new(10, 0);
        let mut a = Spool::create(d.path(), 8, budget.clone()).unwrap();
        a.write(b"123456").await.unwrap();
        assert!(matches!(a.write(b"789").await, Err(SpoolError::TooLarge)));
        let mut b = Spool::create(d.path(), 8, budget.clone()).unwrap();
        assert!(matches!(
            b.write(b"12345").await,
            Err(SpoolError::OverBudget)
        ));
        drop((a, b));
        assert_eq!(budget.room(), 10);
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);

        let mut c = Spool::create(d.path(), 8, budget.clone()).unwrap();
        c.write(b"abc").await.unwrap();
        let to = d.path().join("kept");
        c.finish().await.unwrap().persist(&to).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"abc");
        assert_eq!(budget.room(), 7);
    }
}
