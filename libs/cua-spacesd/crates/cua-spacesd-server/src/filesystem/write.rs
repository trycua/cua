// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Atomic, hashed file writes shared by `WriteFile`, resumable uploads, the
//! `/files` PUT route and teleport file transfers.

use std::io::{ErrorKind, SeekFrom};
use std::path::{Path, PathBuf};

use cua_proto::env::v1::{EntryInfo, ErrorReason, WriteMode};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tonic::{Code, Status};

use crate::error::{io_status, status, StatusBuilder};
use crate::util::{hex_digest, random_id};

use super::offworker::OffWorker;
use super::paths::{entry_info, open_no_pipe};
use super::rename_new;
use super::xattr::{self, Attributes};

/// Parameters of one write.
#[derive(Debug, Clone)]
pub struct WriteTarget {
    /// Final path.
    pub dest: PathBuf,
    /// Existing-file policy.
    pub mode: WriteMode,
    /// Permission bits of the published file, less the umask (0 = 0o644, or
    /// the replaced file's).
    pub permissions: u32,
    /// Create missing parent directories.
    pub create_parents: bool,
    /// Extended attributes to store with the file, and the namespace the
    /// published entry reports them under.
    pub attributes: Attributes,
}

impl WriteTarget {
    /// A target with no metadata.
    pub fn new(dest: PathBuf, mode: WriteMode, permissions: u32, create_parents: bool) -> Self {
        Self {
            dest,
            mode,
            permissions,
            create_parents,
            attributes: Attributes {
                namespace: xattr::DEFAULT_NAMESPACE.to_owned(),
                values: Default::default(),
            },
        }
    }
}

/// An in-progress write. Data goes to a temporary sibling (except in append
/// mode) that is renamed into place by [`AtomicWriter::finish`]. The sibling
/// is readable by its owner only until then, and is removed when the writer is
/// dropped unfinished.
pub struct AtomicWriter {
    target: WriteTarget,
    file: OffWorker<tokio::fs::File>,
    tmp: Option<OffWorker<PartFile>>,
    hasher: Sha256,
    written: u64,
    needs_rewind: bool,
}

/// The name of a temporary file, removed on drop unless it was published.
///
/// Removing it can wait for this runtime, like closing it, so it is kept in an
/// [`OffWorker`].
struct PartFile(Option<PathBuf>);

impl PartFile {
    /// Gives the file its final name.
    fn publish(&mut self, dest: &Path, mode: WriteMode) -> std::io::Result<()> {
        if mode == WriteMode::CreateNew {
            return self.publish_new(dest, |from, to| std::fs::hard_link(from, to));
        }
        let Some(path) = self.0.as_deref() else {
            return Err(ErrorKind::NotFound.into());
        };
        let renamed = std::fs::rename(path, dest);
        if renamed.is_ok() {
            self.0 = None;
        } else {
            self.remove();
        }
        renamed
    }

    /// Gives the file its final name, failing if `dest` appeared meanwhile.
    ///
    /// link(2) does that atomically, but not every file system has hard links:
    /// the Cua Volume and FAT do not. What they answer differs, so after any
    /// other error the file is renamed without replacing, which fails again
    /// where the link failed for a reason of its own.
    fn publish_new(
        &mut self,
        dest: &Path,
        link: impl Fn(&Path, &Path) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        let Some(path) = self.0.as_deref() else {
            return Err(ErrorKind::NotFound.into());
        };
        let published = match link(path, dest) {
            Err(e) if e.kind() != ErrorKind::AlreadyExists => {
                let renamed = rename_new(path, dest);
                if renamed.is_ok() {
                    // Nothing is left under the temporary name.
                    self.0 = None;
                }
                renamed
            }
            linked => linked,
        };
        self.remove();
        published
    }

    fn remove(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Drop for PartFile {
    fn drop(&mut self) {
        self.remove();
    }
}

type Opened = (OffWorker<tokio::fs::File>, Option<OffWorker<PartFile>>);

/// Opens the file a writer fills and stores its attributes. Blocking.
///
/// Everything returned cleans up after itself, so a caller that is cancelled
/// while this runs leaves nothing behind.
fn open_output(target: &WriteTarget) -> Result<Opened, Status> {
    let mut options = std::fs::OpenOptions::new();
    let part = if target.mode == WriteMode::Append {
        options.append(true).create(true);
        None
    } else {
        options.write(true).create_new(true);
        // Without the destination's name, which may already be as long as a
        // name can be.
        Some(parent_of(&target.dest).join(format!(".cua-{}.part", random_id(12))))
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(match (&part, target.permissions) {
            // `finish` sets the final mode, once the content is complete.
            (Some(_), _) => PART_MODE,
            (None, 0) => DEFAULT_MODE,
            (None, mode) => mode,
        });
    }
    let path = part.as_deref().unwrap_or(&target.dest);
    let file = open_no_pipe(&mut options, path)?;
    let part = part.map(|path| OffWorker::new(PartFile(Some(path))));
    if !target.attributes.values.is_empty() {
        #[cfg(unix)]
        let fd = std::os::fd::AsRawFd::as_raw_fd(&file);
        #[cfg(not(unix))]
        let fd = 0;
        if let Err(error) = xattr::set_on_fd(fd, &target.attributes) {
            drop(file);
            if let Some(mut part) = part {
                part.remove();
            }
            return Err(error);
        }
    }
    Ok((OffWorker::new(tokio::fs::File::from_std(file)), part))
}

/// Mode of a temporary file: what it will replace may be private.
#[cfg(unix)]
const PART_MODE: u32 = 0o600;

/// Mode of a new file when none is asked for, less the umask.
#[cfg(unix)]
const DEFAULT_MODE: u32 = 0o644;

/// The umask of this process, which never changes it.
#[cfg(unix)]
fn umask() -> u32 {
    static UMASK: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *UMASK.get_or_init(|| {
        let listed = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|status| {
                let mask = status.lines().find_map(|l| l.strip_prefix("Umask:"))?;
                u32::from_str_radix(mask.trim(), 8).ok()
            });
        listed.unwrap_or_else(|| {
            // umask(2) can only be read by setting it. A file another thread
            // makes in between is more private, never less.
            // SAFETY: umask never fails and touches no memory.
            let mask = unsafe {
                let mask = libc::umask(0o077);
                libc::umask(mask);
                mask
            };
            #[allow(clippy::unnecessary_cast)] // `mode_t` is u16 on macOS.
            {
                mask as u32
            }
        })
    })
}

/// The mode a finished file is published with.
#[cfg(unix)]
async fn final_mode(target: &WriteTarget) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    if target.permissions != 0 {
        return target.permissions & !umask();
    }
    match tokio::fs::metadata(&target.dest).await {
        // The replaced file's, without set-user-ID and the like: the new file
        // belongs to this process (see `remote_mode`).
        Ok(meta) => meta.permissions().mode() & 0o777,
        Err(e) if e.kind() == ErrorKind::NotFound => DEFAULT_MODE & !umask(),
        // What is replaced is unknown, so it may be private.
        Err(_) => PART_MODE,
    }
}

fn parent_of(dest: &Path) -> PathBuf {
    dest.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Precondition checks shared by every writer.
pub async fn prepare(target: &WriteTarget) -> Result<(), Status> {
    let parent = parent_of(&target.dest);
    match tokio::fs::metadata(&parent).await {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(status(
                Code::FailedPrecondition,
                ErrorReason::NotADirectory,
                format!("{}: not a directory", parent.display()),
            ))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && target.create_parents => {
            tokio::fs::create_dir_all(&parent)
                .await
                .map_err(|e| io_status(&e, &parent))?;
        }
        Err(e) => return Err(io_status(&e, &parent)),
    }
    match tokio::fs::metadata(&target.dest).await {
        Ok(meta) if meta.is_dir() => Err(status(
            Code::FailedPrecondition,
            ErrorReason::IsADirectory,
            format!("{}: is a directory", target.dest.display()),
        )),
        Ok(_) if target.mode == WriteMode::CreateNew => Err(StatusBuilder::new(
            Code::AlreadyExists,
            ErrorReason::PathExists,
            format!("{} already exists", target.dest.display()),
        )
        .meta("path", target.dest.display())
        .build()),
        _ => Ok(()),
    }
}

/// Looks-ups of a just-published file before giving up on them.
const STAT_RETRIES: u32 = 5;
const STAT_RETRY_WAIT: std::time::Duration = std::time::Duration::from_millis(40);

/// The metadata of a file that was just renamed into place.
///
/// On a network mount (the Cua Volume's NFS mount on macOS) the client can
/// answer "not found" for the new name for a moment after the rename, though
/// the file is there. The write already succeeded, so a miss is retried a few
/// times and then answered from the file's own metadata, rather than failing
/// a write whose data is on disk.
async fn stat_published<F, Fut>(
    mut stat: F,
    fallback: Option<std::fs::Metadata>,
    retries: u32,
    wait: std::time::Duration,
) -> std::io::Result<std::fs::Metadata>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::io::Result<std::fs::Metadata>>,
{
    let mut attempt = 0;
    loop {
        match stat().await {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if attempt >= retries {
                    return fallback.ok_or(e);
                }
                attempt += 1;
                tokio::time::sleep(wait).await;
            }
            other => return other,
        }
    }
}

impl AtomicWriter {
    /// Validates the target and opens the temporary file.
    pub async fn create(target: WriteTarget) -> Result<Self, Status> {
        prepare(&target).await?;
        let (target, opened) = tokio::task::spawn_blocking(move || {
            let opened = open_output(&target);
            (target, opened)
        })
        .await
        .map_err(|e| crate::error::internal(e.to_string()))?;
        let (file, tmp) = opened?;
        Ok(Self {
            target,
            file,
            tmp,
            hasher: Sha256::new(),
            written: 0,
            needs_rewind: false,
        })
    }

    /// Bytes written so far.
    pub fn written(&self) -> u64 {
        self.written
    }

    /// The file being filled: the temporary one, or in append mode the
    /// destination.
    fn open_path(&self) -> &Path {
        self.tmp
            .as_deref()
            .and_then(|part| part.0.as_deref())
            .unwrap_or(&self.target.dest)
    }

    /// Gives the complete temporary file the mode it is published with.
    #[cfg(unix)]
    async fn set_final_mode(&self) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = final_mode(&self.target).await;
        let permissions = std::fs::Permissions::from_mode(mode);
        match self.file.set_permissions(permissions).await {
            // A file system that keeps no modes (vfat, some network mounts).
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::EPERM | libc::ENOTSUP | libc::ENOSYS)
                ) =>
            {
                tracing::debug!(error = %e, "the file system does not set file modes");
                Ok(())
            }
            other => other,
        }
    }

    /// Appends bytes.
    ///
    /// A `tokio::fs::File` write is buffered and flushed on a background
    /// thread, so an I/O error from one `write_all` can surface only on the
    /// next call, and a failing write can still leave part of its bytes on
    /// disk. If that went unnoticed, `self.written` and the running hash
    /// would count bytes the file never durably held, and `finish` would
    /// publish a short or duplicated file while reporting the expected
    /// size and checksum.
    ///
    /// Each write is flushed here so its own error is charged to it. For
    /// atomic writes (backed by a temporary file), `needs_rewind` is armed
    /// before awaiting so a dropped or cancelled future cannot leave stray
    /// bytes past `self.written`. On error, or before the next write or
    /// `finish` after cancellation, the file is truncated and rewound to
    /// `self.written`. Append mode writes directly to a destination that
    /// already holds prior content and is never rewound.
    pub async fn write(&mut self, data: &[u8]) -> Result<(), Status> {
        let shown = self.open_path().to_path_buf();
        let is_atomic = self.tmp.is_some();
        if self.needs_rewind && is_atomic {
            self.restore_to_written()
                .await
                .map_err(|e| io_status(&e, &shown))?;
        }
        self.needs_rewind = is_atomic;
        if let Err(err) = self.write_flushed(data).await {
            if is_atomic && self.restore_to_written().await.is_ok() {
                self.needs_rewind = false;
            }
            return Err(io_status(&err, &shown));
        }
        self.needs_rewind = false;
        self.hasher.update(data);
        self.written += data.len() as u64;
        Ok(())
    }

    async fn write_flushed(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.file.write_all(data).await?;
        self.file.flush().await
    }

    /// Truncates and seeks back to `self.written` after a failed or cancelled
    /// write, leaving the file length and cursor aligned with the counter and
    /// hash.
    async fn restore_to_written(&mut self) -> std::io::Result<()> {
        // Wait for any cancelled in-flight `tokio::fs::File` write and clear
        // its cached error so the next retry is not rejected with a stale
        // failure from the discarded attempt.
        let _ = self.file.flush().await;
        self.file.set_len(self.written).await?;
        self.file.seek(SeekFrom::Start(self.written)).await?;
        Ok(())
    }

    /// Hex SHA-256 of everything written so far (does not consume).
    pub fn sha256_so_far(&self) -> String {
        hex_digest(self.hasher.clone().finalize())
    }

    /// Verifies size and digest, then publishes atomically. On a mismatch
    /// the data is discarded.
    pub async fn finish(
        mut self,
        expected_size: u64,
        expected_sha256: &str,
    ) -> Result<(EntryInfo, String), Status> {
        let dest = self.target.dest.clone();
        if self.needs_rewind && self.tmp.is_some() {
            if let Err(e) = self.restore_to_written().await {
                self.abort().await;
                return Err(io_status(&e, &dest));
            }
            self.needs_rewind = false;
        }
        if let Err(e) = self.file.flush().await {
            self.abort().await;
            return Err(io_status(&e, &dest));
        }
        if let Err(e) = self.file.sync_all().await {
            self.abort().await;
            return Err(io_status(&e, &dest));
        }
        let written = self.written;
        // Read the open file's own metadata once after `sync_all`: for atomic
        // writes, verify the on-disk length matches the bytes counted and
        // hashed before publishing, and reuse the metadata as the fallback if
        // the destination cannot be looked up right after the rename.
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut published_meta = if self.tmp.is_some() {
            let meta = match self.file.metadata().await {
                Ok(meta) => meta,
                Err(e) => {
                    self.abort().await;
                    return Err(io_status(&e, &dest));
                }
            };
            let on_disk = meta.len();
            if on_disk != written {
                self.abort().await;
                return Err(status(
                    Code::Internal,
                    ErrorReason::Unspecified,
                    format!(
                        "upload was not durably written: {written} bytes accepted, {on_disk} bytes on disk; the transfer was discarded, retry it"
                    ),
                ));
            }
            Some(meta)
        } else {
            self.file.metadata().await.ok()
        };
        let digest = hex_digest(self.hasher.clone().finalize());
        if expected_size != 0 && expected_size != written {
            self.abort().await;
            return Err(StatusBuilder::new(
                Code::FailedPrecondition,
                ErrorReason::ChecksumMismatch,
                format!("expected {expected_size} bytes, received {written}"),
            )
            .meta("path", dest.display())
            .build());
        }
        if !expected_sha256.is_empty() && !expected_sha256.eq_ignore_ascii_case(&digest) {
            self.abort().await;
            return Err(StatusBuilder::new(
                Code::FailedPrecondition,
                ErrorReason::ChecksumMismatch,
                format!("sha256 mismatch: expected {expected_sha256}, got {digest}"),
            )
            .meta("path", dest.display())
            .build());
        }
        #[cfg(unix)]
        if self.tmp.is_some() {
            if let Err(e) = self.set_final_mode().await {
                self.abort().await;
                return Err(io_status(&e, &dest));
            }
            published_meta = self.file.metadata().await.ok().or(published_meta);
        }
        // Closed on a blocking thread (the destination can be on the Cua
        // Volume), before the rename.
        self.file.close_in_place().await;
        if let Some(mut part) = self.tmp.take() {
            // One step that owns the temporary file: a caller cancelled here
            // leaves it either published or removed.
            let (to, mode) = (dest.clone(), self.target.mode);
            tokio::task::spawn_blocking(move || part.publish(&to, mode))
                .await
                .unwrap_or_else(|e| Err(std::io::Error::other(e)))
                .map_err(|e| io_status(&e, &dest))?;
        }
        let meta = stat_published(
            || tokio::fs::metadata(&dest),
            published_meta,
            STAT_RETRIES,
            STAT_RETRY_WAIT,
        )
        .await
        .map_err(|e| io_status(&e, &dest))?;
        let mut entry = entry_info(&dest, &meta);
        let (read_path, namespace) = (dest.clone(), self.target.attributes.namespace.clone());
        entry.metadata =
            tokio::task::spawn_blocking(move || xattr::read(&read_path, &namespace, true))
                .await
                .unwrap_or_default();
        Ok((entry, digest))
    }

    /// Discards the temporary file.
    pub async fn abort(mut self) {
        self.file.close_in_place().await;
        if let Some(part) = self.tmp.take() {
            part.close().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(dest: PathBuf, mode: WriteMode) -> WriteTarget {
        WriteTarget::new(dest, mode, 0, true)
    }

    #[tokio::test]
    async fn a_just_published_file_that_is_not_found_yet_is_retried_then_answered() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("f");
        std::fs::write(&real, b"x").unwrap();
        let meta = std::fs::metadata(&real).unwrap();
        let wait = std::time::Duration::from_millis(1);
        let missing = || std::io::Error::from(std::io::ErrorKind::NotFound);
        // A miss that clears is retried.
        let calls = std::cell::Cell::new(0);
        let got = stat_published(
            || {
                calls.set(calls.get() + 1);
                let r = if calls.get() < 3 {
                    Err(missing())
                } else {
                    Ok(meta.clone())
                };
                async move { r }
            },
            None,
            5,
            wait,
        )
        .await;
        assert!(got.is_ok());
        assert_eq!(calls.get(), 3);
        // A miss that stays is answered from the file's own metadata.
        let got = stat_published(|| async { Err(missing()) }, Some(meta.clone()), 2, wait).await;
        assert_eq!(got.unwrap().len(), 1);
        // With nothing to fall back on, the error is still the error.
        let got = stat_published(|| async { Err(missing()) }, None, 2, wait).await;
        assert_eq!(got.unwrap_err().kind(), std::io::ErrorKind::NotFound);
        // Other errors are not retried.
        let calls = std::cell::Cell::new(0);
        let got = stat_published(
            || {
                calls.set(calls.get() + 1);
                async { Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)) }
            },
            Some(meta),
            5,
            wait,
        )
        .await;
        assert_eq!(
            got.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert_eq!(calls.get(), 1);
    }

    #[tokio::test]
    async fn writes_atomically_and_verifies_sha() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("sub/f.bin");
        let mut w = AtomicWriter::create(target(dest.clone(), WriteMode::Overwrite))
            .await
            .unwrap();
        w.write(b"hello ").await.unwrap();
        assert!(!dest.exists(), "not visible before commit");
        w.write(b"world").await.unwrap();
        let sha = hex_digest(Sha256::digest(b"hello world"));
        let (entry, digest) = w.finish(11, &sha).await.unwrap();
        assert_eq!(digest, sha);
        assert_eq!(entry.size, 11);
        assert_eq!(std::fs::read(&dest).unwrap(), b"hello world");
    }

    #[tokio::test]
    async fn sha_mismatch_discards_everything() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("f.bin");
        let mut w = AtomicWriter::create(target(dest.clone(), WriteMode::Overwrite))
            .await
            .unwrap();
        w.write(b"data").await.unwrap();
        let error = w.finish(0, &"0".repeat(64)).await.unwrap_err();
        assert_eq!(
            crate::error::error_info(&error).unwrap().reason,
            ErrorReason::ChecksumMismatch as i32
        );
        assert!(!dest.exists());
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "temp removed"
        );
    }

    #[tokio::test]
    async fn create_new_refuses_existing() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("f");
        std::fs::write(&dest, b"x").unwrap();
        let error = AtomicWriter::create(target(dest, WriteMode::CreateNew))
            .await
            .err()
            .unwrap();
        assert_eq!(error.code(), Code::AlreadyExists);
    }

    #[tokio::test]
    async fn finish_refuses_a_file_shorter_on_disk_than_counted() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("f.bin");
        std::fs::write(&dest, b"original").unwrap();
        let data: &[u8] = &[b'a'; 1024];
        let mut w = AtomicWriter::create(target(dest.clone(), WriteMode::Overwrite))
            .await
            .unwrap();
        w.write(data).await.unwrap();
        let tmp = w.open_path().to_path_buf();
        assert_ne!(tmp, dest, "overwrite uses a temp file");
        let short = std::fs::OpenOptions::new().write(true).open(&tmp).unwrap();
        short.set_len(1000).unwrap();
        drop(short);

        let sha = hex_digest(Sha256::digest(data));
        let error = w.finish(1024, &sha).await.unwrap_err();
        assert_eq!(error.code(), Code::Internal, "{error:?}");
        assert!(
            error
                .message()
                .contains("1024 bytes accepted, 1000 bytes on disk"),
            "unexpected message: {}",
            error.message()
        );
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            b"original",
            "a short file must not replace the target"
        );
        assert!(!tmp.exists(), "the temp file is discarded");
    }

    #[tokio::test]
    async fn finish_refuses_a_file_longer_on_disk_than_counted() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("f.bin");
        std::fs::write(&dest, b"original").unwrap();
        let data: &[u8] = &[b'a'; 1024];
        let mut w = AtomicWriter::create(target(dest.clone(), WriteMode::Overwrite))
            .await
            .unwrap();
        w.write(data).await.unwrap();
        let tmp = w.open_path().to_path_buf();
        assert_ne!(tmp, dest, "overwrite uses a temp file");
        let long = std::fs::OpenOptions::new().write(true).open(&tmp).unwrap();
        long.set_len(1100).unwrap();
        drop(long);

        let sha = hex_digest(Sha256::digest(data));
        let error = w.finish(1024, &sha).await.unwrap_err();
        assert_eq!(error.code(), Code::Internal, "{error:?}");
        assert!(
            error
                .message()
                .contains("1024 bytes accepted, 1100 bytes on disk"),
            "unexpected message: {}",
            error.message()
        );
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            b"original",
            "a longer file must not replace the target"
        );
        assert!(!tmp.exists(), "the temp file is discarded");
    }

    #[tokio::test]
    async fn write_rewinds_and_recovers_after_stale_partial_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("f.bin");
        let mut w = AtomicWriter::create(target(dest.clone(), WriteMode::Overwrite))
            .await
            .unwrap();
        w.write(b"hello ").await.unwrap();
        assert_eq!(w.written(), 6);
        // Simulate a cancelled or failed write that left stray bytes on disk
        // and advanced the fd cursor past `written` without updating state.
        w.file.write_all(b"STALE_TAIL").await.unwrap();
        w.file.flush().await.unwrap();
        w.needs_rewind = true;

        w.write(b"world").await.unwrap();
        assert!(!w.needs_rewind);
        assert_eq!(w.written(), 11);
        let sha = hex_digest(Sha256::digest(b"hello world"));
        let (entry, digest) = w.finish(11, &sha).await.unwrap();
        assert_eq!(digest, sha);
        assert_eq!(entry.size, 11);
        assert_eq!(std::fs::read(&dest).unwrap(), b"hello world");
    }

    #[tokio::test]
    async fn finish_rewinds_stale_partial_bytes_before_committing() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("f.bin");
        let mut w = AtomicWriter::create(target(dest.clone(), WriteMode::Overwrite))
            .await
            .unwrap();
        w.write(b"hello").await.unwrap();
        w.file.write_all(b"STALE_TAIL").await.unwrap();
        w.file.flush().await.unwrap();
        w.needs_rewind = true;

        let sha = hex_digest(Sha256::digest(b"hello"));
        let (entry, digest) = w.finish(5, &sha).await.unwrap();
        assert_eq!(digest, sha);
        assert_eq!(entry.size, 5);
        assert_eq!(std::fs::read(&dest).unwrap(), b"hello");
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// Waits for a removal that a drop left to the blocking pool.
    async fn assert_emptied(dir: &Path) {
        for _ in 0..500 {
            if std::fs::read_dir(dir).unwrap().next().is_none() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("a temporary file was left behind");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_private_file_stays_private_while_it_is_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("secret");
        std::fs::write(&dest, b"old").unwrap();
        set_mode(&dest, 0o600);
        let mut w = AtomicWriter::create(target(dest.clone(), WriteMode::Overwrite))
            .await
            .unwrap();
        let tmp = w.open_path().to_path_buf();
        assert_ne!(tmp, dest);
        assert_eq!(mode_of(&tmp), 0o600, "private before any content");
        w.write(b"new secret").await.unwrap();
        assert_eq!(mode_of(&tmp), 0o600, "private with content");
        let (entry, _) = w.finish(0, "").await.unwrap();
        assert_eq!(entry.mode & 0o7777, 0o600);
        assert_eq!(mode_of(&dest), 0o600);
        assert_eq!(std::fs::read(&dest).unwrap(), b"new secret");
        assert!(!tmp.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_final_mode_is_set_only_when_published() {
        let dir = tempfile::tempdir().unwrap();
        // (mode of the replaced file, requested, published)
        let cases = [
            (None, 0, 0o644 & !umask()),
            (None, 0o755, 0o755 & !umask()),
            (None, 0o666, 0o666 & !umask()),
            (Some(0o640), 0, 0o640),
            (Some(0o666), 0, 0o666),
            (Some(0o4755), 0, 0o755),
            (Some(0o600), 0o644, 0o644 & !umask()),
        ];
        for (i, (old, requested, published)) in cases.into_iter().enumerate() {
            for mode in [WriteMode::Overwrite, WriteMode::CreateNew] {
                let dest = dir.path().join(format!("{i}-{mode:?}"));
                if let Some(old) = old {
                    if mode == WriteMode::CreateNew {
                        continue;
                    }
                    std::fs::write(&dest, b"old").unwrap();
                    set_mode(&dest, old);
                }
                let mut t = target(dest.clone(), mode);
                t.permissions = requested;
                let mut w = AtomicWriter::create(t).await.unwrap();
                w.write(b"x").await.unwrap();
                assert_eq!(mode_of(w.open_path()), 0o600, "case {i} {mode:?}");
                w.finish(0, "").await.unwrap();
                assert_eq!(mode_of(&dest), published, "case {i} {mode:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_dropped_writer_removes_its_temporary_file() {
        for mode in [WriteMode::Overwrite, WriteMode::CreateNew] {
            let dir = tempfile::tempdir().unwrap();
            let mut w = AtomicWriter::create(target(dir.path().join("f"), mode))
                .await
                .unwrap();
            w.write(b"half").await.unwrap();
            assert!(w.open_path().exists());
            drop(w);
            assert_emptied(dir.path()).await;
        }
    }

    #[tokio::test]
    async fn a_cancelled_upload_removes_its_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("f");
        let (ready, started) = tokio::sync::oneshot::channel();
        let upload = tokio::spawn(async move {
            let mut w = AtomicWriter::create(target(dest, WriteMode::Overwrite))
                .await
                .unwrap();
            w.write(b"half").await.unwrap();
            ready.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        started.await.unwrap();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        upload.abort();
        assert!(upload.await.unwrap_err().is_cancelled());
        assert_emptied(dir.path()).await;
    }

    #[test]
    fn a_writer_dropped_after_its_runtime_removes_its_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let w = runtime.block_on(async {
            let mut w = AtomicWriter::create(target(dir.path().join("f"), WriteMode::Overwrite))
                .await
                .unwrap();
            w.write(b"half").await.unwrap();
            w
        });
        drop(runtime);
        assert!(w.open_path().exists());
        drop(w);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn dropping_leaves_the_destination_alone() {
        let dir = tempfile::tempdir().unwrap();
        // Overwriting: the old content stays.
        let dest = dir.path().join("f");
        std::fs::write(&dest, b"old").unwrap();
        let mut w = AtomicWriter::create(target(dest.clone(), WriteMode::Overwrite))
            .await
            .unwrap();
        w.write(b"half").await.unwrap();
        let tmp = w.open_path().to_path_buf();
        drop(w);
        for _ in 0..500 {
            if !tmp.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!tmp.exists());
        assert_eq!(std::fs::read(&dest).unwrap(), b"old");
        // Appending: there is no temporary file, so nothing is removed.
        let mut w = AtomicWriter::create(target(dest.clone(), WriteMode::Append))
            .await
            .unwrap();
        w.write(b"+").await.unwrap();
        assert_eq!(w.open_path(), dest);
        drop(w);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(std::fs::read(&dest).unwrap(), b"old+");
    }

    #[tokio::test]
    async fn a_failed_publish_removes_the_temporary_file() {
        for mode in [WriteMode::Overwrite, WriteMode::CreateNew] {
            let dir = tempfile::tempdir().unwrap();
            let dest = dir.path().join("f");
            let mut w = AtomicWriter::create(target(dest.clone(), mode))
                .await
                .unwrap();
            w.write(b"x").await.unwrap();
            // Neither a rename nor a link replaces a folder.
            std::fs::create_dir(&dest).unwrap();
            assert!(w.finish(0, "").await.is_err());
            assert!(dest.is_dir());
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn create_new_without_hard_links_publishes_but_never_replaces() {
        for kind in [
            ErrorKind::Unsupported,
            ErrorKind::PermissionDenied,
            ErrorKind::Other,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (tmp, dest) = (dir.path().join("tmp"), dir.path().join("f"));
            let publish = |content: &str| {
                std::fs::write(&tmp, content).unwrap();
                PartFile(Some(tmp.clone())).publish_new(&dest, |_, _| Err(kind.into()))
            };
            publish("first").unwrap();
            assert_eq!(std::fs::read(&dest).unwrap(), b"first");
            assert!(!tmp.exists());

            let error = publish("second").unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AlreadyExists, "{kind}: {error}");
            assert_eq!(std::fs::read(&dest).unwrap(), b"first");
            assert!(!tmp.exists());
        }
    }

    /// A mounted FAT disk image: a file system without hard links.
    #[cfg(target_os = "macos")]
    struct FatVolume {
        mount: PathBuf,
        _dir: tempfile::TempDir,
    }

    #[cfg(target_os = "macos")]
    impl FatVolume {
        fn mount() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let (image, mount) = (dir.path().join("fat.dmg"), dir.path().join("mnt"));
            std::fs::create_dir(&mount).unwrap();
            let hdiutil = |args: &[&str], path: &Path| {
                let out = std::process::Command::new("hdiutil")
                    .args(args)
                    .arg(path)
                    .output()
                    .unwrap();
                assert!(out.status.success(), "hdiutil {args:?}: {out:?}");
            };
            hdiutil(
                &["create", "-size", "4m", "-fs", "MS-DOS", "-volname", "FAT"],
                &image,
            );
            let at = mount.to_str().unwrap();
            hdiutil(&["attach", "-nobrowse", "-mountpoint", at], &image);
            Self { mount, _dir: dir }
        }
    }

    #[cfg(target_os = "macos")]
    impl Drop for FatVolume {
        fn drop(&mut self) {
            let _ = std::process::Command::new("hdiutil")
                .args(["detach", "-force"])
                .arg(&self.mount)
                .output();
        }
    }

    /// Like the Cua Volume, which has no hard links either.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn create_new_works_on_a_file_system_without_hard_links() {
        let volume = FatVolume::mount();
        let dest = volume.mount.join("new.txt");
        std::fs::write(volume.mount.join("a"), b"x").unwrap();
        assert!(
            std::fs::hard_link(volume.mount.join("a"), volume.mount.join("b")).is_err(),
            "the volume has hard links, so this test shows nothing"
        );

        let mut w = AtomicWriter::create(target(dest.clone(), WriteMode::CreateNew))
            .await
            .unwrap();
        let tmp = w.open_path().to_path_buf();
        w.write(b"content").await.unwrap();
        let (entry, _) = w.finish(0, "").await.unwrap();
        assert_eq!(entry.size, 7);
        assert_eq!(std::fs::read(&dest).unwrap(), b"content");
        assert!(!tmp.exists());

        // A file that appears during the upload is still never replaced.
        let dest = volume.mount.join("raced.txt");
        let mut w = AtomicWriter::create(target(dest.clone(), WriteMode::CreateNew))
            .await
            .unwrap();
        let tmp = w.open_path().to_path_buf();
        w.write(b"late").await.unwrap();
        std::fs::write(&dest, b"first").unwrap();
        let error = w.finish(0, "").await.unwrap_err();
        assert_eq!(error.code(), Code::AlreadyExists, "{error}");
        assert_eq!(std::fs::read(&dest).unwrap(), b"first");
        assert!(!tmp.exists());
    }

    #[tokio::test]
    async fn append_mode_appends() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("log");
        std::fs::write(&dest, b"a").unwrap();
        let mut w = AtomicWriter::create(target(dest.clone(), WriteMode::Append))
            .await
            .unwrap();
        w.write(b"b").await.unwrap();
        w.finish(0, "").await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"ab");
    }

    #[tokio::test]
    async fn metadata_is_published_with_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("m.bin");
        let mut t = target(dest.clone(), WriteMode::Overwrite);
        t.attributes = Attributes::from_request(
            "user.e2b.",
            &[("k".to_owned(), "v".to_owned())].into_iter().collect(),
        )
        .unwrap();
        let mut w = match AtomicWriter::create(t).await {
            Ok(w) => w,
            // A file system without user.* attributes (some tmpfs).
            Err(e) if e.code() == Code::FailedPrecondition => return,
            Err(e) => panic!("{e}"),
        };
        w.write(b"x").await.unwrap();
        let (entry, _) = w.finish(0, "").await.unwrap();
        assert_eq!(entry.metadata.get("k").map(String::as_str), Some("v"));
        assert_eq!(
            xattr::read(&dest, "user.e2b.", true)
                .get("k")
                .map(String::as_str),
            Some("v")
        );
    }
}
