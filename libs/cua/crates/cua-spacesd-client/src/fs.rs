//! Files: chunked, SHA-256-verified, resumable upload and download.
//!
//! Upload uses the native `WriteFile` client stream on HTTP/2 and the
//! resumable `BeginUpload` / `UploadChunk` / `CommitUpload` protocol on
//! gRPC-Web (or when [`UploadOptions::resumable`] is set, or after a native
//! stream breaks). Resumable uploads derive a deterministic upload id from
//! the destination and content hash, so an interrupted transfer — even from
//! a new process — continues from the server's `received_bytes`.
//!
//! An append reaches the file as it is sent, so nothing of it may be sent
//! twice: it uses the resumable protocol on either transport, under an id of
//! its own, and an interrupted chunk is repeated at its offset, which the
//! guest takes at most once. Never started over, it fails when the guest no
//! longer knows it.

use crate::{
    client::SpacesdClient,
    error::{Error, ErrorDetails, Result, printable},
    host_path::{new_host_file_under, publish_new},
    process::duration_pb,
    transport::Transport,
};
use bytes::Bytes;
use cua_proto::env::v1::{
    self as pb, read_file_response::Message as ReadMsg, write_file_request::Message as WriteMsg,
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

/// Capability: file calls accept `run_as` (act as another guest user).
pub const RUN_AS_FEATURE: &str = "fs.run_as";
/// Capability: writes accept `metadata` (extended attributes) and entries
/// report it.
pub const XATTR_FEATURE: &str = "fs.xattr";

/// Who a file call acts as and which extended-attribute namespace it reports.
///
/// `run_as` makes the guest perform the operation with that user's identity
/// (uid, gid, groups): permission checks are that user's, and created files
/// are owned by that user. It needs a guest agent that switches users
/// itself (root, or `CAP_SETUID` and `CAP_SETGID`, as the Linux images
/// grant: see [`crate::RunAsMode`]) or, on older images, passwordless
/// `sudo`; otherwise the call fails with a permission error that says why. `xattr_namespace` is the extended-attribute prefix
/// whose values come back in `EntryInfo.metadata` (default
/// `user.cua.meta.`; it must start with `user.` and end with `.`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileAccess {
    /// Guest user to act as. `None`: the agent's own user.
    pub run_as: Option<String>,
    /// Extended-attribute namespace. `None`: `user.cua.meta.`.
    pub xattr_namespace: Option<String>,
}

impl FileAccess {
    /// Acts as `user`.
    pub fn user(user: impl Into<String>) -> Self {
        Self {
            run_as: Some(user.into()),
            xattr_namespace: None,
        }
    }

    pub(crate) fn run_as_string(&self) -> String {
        self.run_as.clone().unwrap_or_default()
    }

    pub(crate) fn namespace_string(&self) -> String {
        self.xattr_namespace.clone().unwrap_or_default()
    }
}

/// What to upload.
#[derive(Clone, Debug)]
pub enum UploadSource {
    /// In-memory bytes.
    Bytes(Bytes),
    /// A local file, streamed.
    File(PathBuf),
}

impl From<Bytes> for UploadSource {
    fn from(b: Bytes) -> Self {
        UploadSource::Bytes(b)
    }
}

impl From<Vec<u8>> for UploadSource {
    fn from(b: Vec<u8>) -> Self {
        UploadSource::Bytes(b.into())
    }
}

impl From<&[u8]> for UploadSource {
    fn from(b: &[u8]) -> Self {
        UploadSource::Bytes(Bytes::copy_from_slice(b))
    }
}

impl From<&str> for UploadSource {
    fn from(s: &str) -> Self {
        UploadSource::Bytes(Bytes::copy_from_slice(s.as_bytes()))
    }
}

impl From<PathBuf> for UploadSource {
    fn from(p: PathBuf) -> Self {
        UploadSource::File(p)
    }
}

impl From<&Path> for UploadSource {
    fn from(p: &Path) -> Self {
        UploadSource::File(p.to_path_buf())
    }
}

impl UploadSource {
    async fn len(&self) -> Result<u64> {
        Ok(match self {
            UploadSource::Bytes(b) => b.len() as u64,
            UploadSource::File(p) => tokio::fs::metadata(p).await?.len(),
        })
    }

    async fn sha256(&self) -> Result<String> {
        match self {
            UploadSource::Bytes(b) => {
                let b = b.clone();
                Ok(
                    tokio::task::spawn_blocking(move || hex::encode(Sha256::digest(&b)))
                        .await
                        .map_err(|e| Error::Protocol(e.to_string()))?,
                )
            }
            UploadSource::File(p) => {
                let mut f = tokio::fs::File::open(p).await?;
                let mut hasher = Sha256::new();
                let mut buf = vec![0u8; 1024 * 1024];
                loop {
                    let n = f.read(&mut buf).await?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&buf[..n]);
                }
                Ok(hex::encode(hasher.finalize()))
            }
        }
    }

    /// Reads `len` bytes at `offset`.
    async fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        match self {
            UploadSource::Bytes(b) => {
                let start = (offset as usize).min(b.len());
                let end = (start + len).min(b.len());
                Ok(b[start..end].to_vec())
            }
            UploadSource::File(p) => {
                let mut f = tokio::fs::File::open(p).await?;
                f.seek(std::io::SeekFrom::Start(offset)).await?;
                let mut buf = vec![0u8; len];
                let mut filled = 0;
                while filled < len {
                    let n = f.read(&mut buf[filled..]).await?;
                    if n == 0 {
                        break;
                    }
                    filled += n;
                }
                buf.truncate(filled);
                Ok(buf)
            }
        }
    }
}

/// Upload options.
#[derive(Clone, Debug, Default)]
pub struct UploadOptions {
    /// Existing-file behaviour.
    pub mode: pb::WriteMode,
    /// Permission bits for a new file (0 = 0o644).
    pub permissions: u32,
    /// Create missing parents.
    pub create_parents: bool,
    /// Chunk size (0 = server preferred, else 1 MiB).
    pub chunk_size: usize,
    /// Force (`Some(true)`) or forbid (`Some(false)`) the resumable protocol.
    /// `None` picks `WriteFile` on native gRPC and resumable on gRPC-Web
    /// and for an append.
    pub resumable: Option<bool>,
    /// Explicit upload id (resumable protocol). Default: derived from the
    /// path and SHA-256, or random for an append (two of the same bytes are
    /// two appends).
    pub upload_id: Option<String>,
    /// Partial-upload TTL on the server.
    pub ttl: Option<Duration>,
    /// Progress counter updated with bytes acknowledged by the server.
    pub progress: Option<Arc<AtomicU64>>,
    /// Guest user to write as (the file is owned by that user). See
    /// [`FileAccess`].
    pub run_as: Option<String>,
    /// Extended attributes stored with the file (limits: 32 keys, keys of
    /// 1-128 bytes of `[A-Za-z0-9._:/@+-]`, values up to 1024 bytes, 3072
    /// bytes in all).
    pub metadata: BTreeMap<String, String>,
    /// Extended-attribute namespace for `metadata` (default `user.cua.meta.`).
    pub xattr_namespace: Option<String>,
}

/// Result of an upload.
#[derive(Clone, Debug)]
pub struct UploadResult {
    /// The written file.
    pub entry: Option<pb::EntryInfo>,
    /// Lowercase hex SHA-256 (verified against the server's).
    pub sha256: String,
    /// Bytes uploaded.
    pub size: u64,
    /// Whether the resumable protocol was used.
    pub resumable: bool,
    /// Number of times the transfer resumed after an interruption.
    pub resumes: u32,
}

/// Download options.
#[derive(Clone, Debug, Default)]
pub struct DownloadOptions {
    /// First byte.
    pub offset: u64,
    /// Max bytes (0 = to EOF).
    pub length: u64,
    /// Chunk size hint.
    pub chunk_size: u32,
    /// Progress counter (bytes received).
    pub progress: Option<Arc<AtomicU64>>,
    /// Guest user to read as. See [`FileAccess`].
    pub run_as: Option<String>,
}

/// Result of a download to a sink.
#[derive(Clone, Debug)]
pub struct DownloadResult {
    /// Bytes received.
    pub size: u64,
    /// SHA-256 of all bytes received.
    pub sha256: String,
    /// Number of times the transfer resumed.
    pub resumes: u32,
}

/// From this size an upload uses the driver's largest chunk.
const LARGE_UPLOAD_BYTES: u64 = 8 * 1024 * 1024;

/// Entries kept from one listing at most.
const MAX_LISTED_ENTRIES: usize = 2_000_000;

fn resumable_id(path: &str, sha: &str) -> String {
    let mut h = Sha256::new();
    h.update(path.as_bytes());
    h.update([0]);
    h.update(sha.as_bytes());
    format!("cua-{}", &hex::encode(h.finalize())[..32])
}

impl SpacesdClient {
    /// Uploads `source` to `path` (see the module docs for the protocol).
    pub async fn upload(
        &self,
        path: &str,
        source: impl Into<UploadSource>,
        options: UploadOptions,
    ) -> Result<UploadResult> {
        let source = source.into();
        self.require_file_features(options.run_as.as_deref(), !options.metadata.is_empty())
            .await?;
        let size = source.len().await?;
        let sha = source.sha256().await?;
        let (preferred, max) = self.chunk_limits().await;
        let chunk = match options.chunk_size {
            // A large file goes in the largest chunks the driver takes:
            // fewer messages, each a big write on both ends.
            0 if size >= LARGE_UPLOAD_BYTES => max,
            0 => preferred,
            n => n.min(max),
        }
        .max(1);
        let append = options.mode == pb::WriteMode::Append;
        #[cfg(unix)]
        if size >= cua_proto::bulk::MIN_BYTES
            && options.resumable != Some(true)
            // What the lane leaves undone is sent again from the start.
            && !append
            // The bulk lane writes as cua-spacesd's own user: not for a
            // write as another user.
            && options.run_as.as_deref().is_none_or(str::is_empty)
            && options.metadata.is_empty()
            && let Some(lane) = self.bulk_lane()
            && let Some(done) = self
                .bulk_push(&lane, path, &source, size, &sha, &options)
                .await?
        {
            return Ok(done);
        }
        let resumable = options
            .resumable
            .unwrap_or(append || self.transport() == Transport::GrpcWeb);
        if resumable || self.transport() == Transport::GrpcWeb {
            return self
                .upload_resumable(path, &source, size, &sha, chunk, &options, 0)
                .await;
        }
        match self
            .upload_stream(path, &source, size, &sha, chunk, &options)
            .await
        {
            Ok(r) => Ok(r),
            // A broken stream cannot be resumed; continue with the resumable
            // protocol, which can.
            Err(e) if e.is_retryable() && options.resumable != Some(false) => {
                tracing::debug!(error = %e, "WriteFile interrupted; switching to resumable upload");
                if let Some(p) = &options.progress {
                    p.store(0, Ordering::Relaxed);
                }
                self.upload_resumable(path, &source, size, &sha, chunk, &options, 1)
                    .await
            }
            Err(e) => Err(e),
        }
    }

    pub(crate) fn upload_header(
        path: &str,
        size: u64,
        sha: &str,
        options: &UploadOptions,
    ) -> pb::WriteFileHeader {
        pb::WriteFileHeader {
            path: path.to_string(),
            mode: options.mode as i32,
            permissions: options.permissions,
            create_parents: options.create_parents,
            expected_size: size,
            expected_sha256: sha.to_string(),
            run_as: options.run_as.clone().unwrap_or_default(),
            metadata: options
                .metadata
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            xattr_namespace: options.xattr_namespace.clone().unwrap_or_default(),
        }
    }

    async fn upload_stream(
        &self,
        path: &str,
        source: &UploadSource,
        size: u64,
        sha: &str,
        chunk: usize,
        options: &UploadOptions,
    ) -> Result<UploadResult> {
        let header = Self::upload_header(path, size, sha, options);
        let (tx, rx) = tokio::sync::mpsc::channel::<pb::WriteFileRequest>(4);
        let sent = Arc::new(AtomicU64::new(0));
        let mut producer = {
            let source = source.clone();
            let progress = options.progress.clone();
            let sent = sent.clone();
            tokio::spawn(async move {
                if tx
                    .send(pb::WriteFileRequest {
                        message: Some(WriteMsg::Header(header)),
                    })
                    .await
                    .is_err()
                {
                    return Ok(());
                }
                // A file is opened once and read in order.
                let mut file = match &source {
                    UploadSource::File(p) => Some(tokio::fs::File::open(p).await?),
                    UploadSource::Bytes(_) => None,
                };
                let mut offset = 0u64;
                while offset < size {
                    let data = match file.as_mut() {
                        Some(f) => read_chunk(f, chunk).await?,
                        None => source.read_at(offset, chunk).await?,
                    };
                    if data.is_empty() {
                        break;
                    }
                    offset += data.len() as u64;
                    if tx
                        .send(pb::WriteFileRequest {
                            message: Some(WriteMsg::Data(data)),
                        })
                        .await
                        .is_err()
                    {
                        break;
                    }
                    sent.store(offset, Ordering::Relaxed);
                    if let Some(p) = &progress {
                        p.store(offset, Ordering::Relaxed);
                    }
                }
                Ok::<_, Error>(())
            })
        };
        // The guest may take as long as the data needs, but not stop taking
        // it, nor answer and leave the rest hanging.
        let mut client = self.filesystem();
        let answer = while_moving(
            client.write_file(tokio_stream::wrappers::ReceiverStream::new(rx)),
            &sent,
            self.long_call_timeout(),
        )
        .await;
        let resp = match answer {
            Ok(Ok(resp)) => resp.into_inner(),
            Ok(Err(status)) => {
                producer.abort();
                return Err(status.into());
            }
            Err(e) => {
                producer.abort();
                return Err(e);
            }
        };
        match tokio::time::timeout(self.inner.options.call_timeout, &mut producer).await {
            Ok(produced) => produced.map_err(|e| Error::Protocol(e.to_string()))??,
            Err(_) => {
                producer.abort();
                return Err(Error::Protocol(
                    "the Space answered an upload before taking all of it".into(),
                ));
            }
        }
        verify(sha, &resp.sha256)?;
        Ok(UploadResult {
            entry: resp.entry,
            sha256: resp.sha256,
            size,
            resumable: false,
            resumes: 0,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn upload_resumable(
        &self,
        path: &str,
        source: &UploadSource,
        size: u64,
        sha: &str,
        chunk: usize,
        options: &UploadOptions,
        mut resumes: u32,
    ) -> Result<UploadResult> {
        let append = options.mode == pb::WriteMode::Append;
        let upload_id = options.upload_id.clone().unwrap_or_else(|| {
            if append {
                format!("cua-{:032x}", rand::random::<u128>())
            } else {
                resumable_id(path, sha)
            }
        });
        let policy = self.retry_policy();
        let begin_req = pb::BeginUploadRequest {
            header: Some(Self::upload_header(path, size, sha, options)),
            upload_id: upload_id.clone(),
            ttl: options.ttl.map(duration_pb),
        };
        let begin = |req: pb::BeginUploadRequest| async move {
            policy
                .run(|_| {
                    let req = req.clone();
                    async move { self.call(self.filesystem().begin_upload(req)).await }
                })
                .await
        };
        let started = begin(begin_req.clone()).await?;
        let upload_id = started.upload_id.clone();
        let chunk = if started.max_chunk_bytes > 0 {
            chunk.min(started.max_chunk_bytes as usize)
        } else {
            chunk
        };
        let mut offset = started.received_bytes;
        if offset > 0 {
            resumes = resumes.max(1);
        }
        let mut failures = 0u32;
        // Only bytes the guest never held before count as progress: one that
        // goes back and forth, or stands still, runs out of attempts.
        let mut furthest = offset;
        while offset < size {
            let data = source.read_at(offset, chunk).await?;
            if data.is_empty() {
                return Err(Error::Protocol(format!(
                    "source ended at {offset} of {size} bytes"
                )));
            }
            let req = pb::UploadChunkRequest {
                upload_id: upload_id.clone(),
                offset,
                data,
                ..Default::default()
            };
            let (held, moved) = match self.long_call(self.filesystem().upload_chunk(req)).await {
                Ok(resp) => (resp.received_bytes, resp.received_bytes > offset),
                Err(Error::OffsetMismatch {
                    expected_offset: Some(expected),
                    ..
                }) => (expected, false),
                Err(e) if e.is_retryable() && failures + 1 < policy.max_attempts => {
                    failures += 1;
                    resumes += 1;
                    tracing::debug!(offset, error = %e, "upload interrupted; resuming");
                    tokio::time::sleep(policy.backoff(failures)).await;
                    // Ask the server where it is. One that lost the upload
                    // begins it anew, which must not happen to an append: its
                    // chunk is repeated instead.
                    if !append {
                        offset = begin(begin_req.clone()).await?.received_bytes;
                    }
                    continue;
                }
                Err(e) => return Err(e),
            };
            offset = held;
            if offset > furthest {
                furthest = offset;
                failures = 0;
            } else if !moved {
                failures += 1;
                if failures >= policy.max_attempts {
                    return Err(Error::Protocol(format!(
                        "the Space stopped taking the upload at {offset} of {size} bytes"
                    )));
                }
                tokio::time::sleep(policy.backoff(failures)).await;
            }
            if let Some(p) = &options.progress {
                p.store(offset, Ordering::Relaxed);
            }
        }
        let committed = policy
            .run(|_| {
                let req = pb::CommitUploadRequest {
                    upload_id: upload_id.clone(),
                    sha256: sha.to_string(),
                };
                async move { self.long_call(self.filesystem().commit_upload(req)).await }
            })
            .await?;
        verify(sha, &committed.sha256)?;
        Ok(UploadResult {
            entry: committed.entry,
            sha256: committed.sha256,
            size,
            resumable: true,
            resumes,
        })
    }

    /// Downloads `path` into memory, verifying SHA-256 per segment. At most
    /// [`crate::ConnectOptions::max_collected_bytes`].
    pub async fn download(&self, path: &str) -> Result<Bytes> {
        Ok(self.download_vec(path).await?.into())
    }

    /// [`SpacesdClient::download`] into a `Vec` (sized from the file's
    /// entry up front, so the bytes are copied once).
    pub async fn download_vec(&self, path: &str) -> Result<Vec<u8>> {
        self.download_vec_with(path, DownloadOptions::default())
            .await
    }

    /// [`SpacesdClient::download_vec`] with options, under the same limit.
    pub async fn download_vec_with(&self, path: &str, options: DownloadOptions) -> Result<Vec<u8>> {
        let mut sink = InMemory {
            client: self,
            bytes: Vec::new(),
        };
        self.download_with(path, options, &mut sink).await?;
        Ok(sink.bytes)
    }

    /// The bytes `offset .. offset + length` of `path` (`None`: to the end),
    /// as slicing a whole download would give them: every byte comes from one
    /// read, and a range past the end is cut short there, or empty. Reads as
    /// `run_as`, and keeps at most
    /// [`crate::ConnectOptions::max_collected_bytes`].
    pub async fn download_range(
        &self,
        path: &str,
        offset: u64,
        length: Option<u64>,
        run_as: Option<&str>,
    ) -> Result<Vec<u8>> {
        let read = async |offset, length| {
            let options = DownloadOptions {
                offset,
                length,
                run_as: run_as.map(Into::into),
                ..Default::default()
            };
            self.download_vec_with(path, options).await
        };
        // No bytes to ask for (no file reaches past `i64::MAX`), but the
        // errors of a read.
        if length == Some(0) || offset > i64::MAX as u64 {
            read(0, 1).await?;
            return Ok(Vec::new());
        }
        // To `DownloadOptions`, a length of 0 means to the end.
        let limit = length.map_or(0, |n| n.min(u64::MAX - offset));
        let ranged = read(offset, limit).await;
        // Files the kernel makes up have no size, and many cannot be read
        // from an offset: they answer with nothing or an error.
        let maybe_unseekable = match &ranged {
            Ok(bytes) => bytes.is_empty(),
            Err(e) => matches!(e, Error::Internal(_)) || is_invalid_argument(e),
        };
        if offset == 0 || !maybe_unseekable {
            return ranged;
        }
        let access = FileAccess {
            run_as: run_as.map(Into::into),
            ..Default::default()
        };
        let Ok(entry) = self.stat_with(path, false, &access).await else {
            return ranged;
        };
        let seek_refused = ranged.as_ref().is_err_and(is_invalid_argument);
        if entry.size > 0 {
            // A filesystem refuses to seek past its largest file: that is the
            // end of a file that can be read. Any other error stands, even if
            // the file has become shorter than `offset` since.
            if seek_refused && offset >= entry.size && read(0, 1).await.is_ok() {
                return Ok(Vec::new());
            }
            return ranged;
        }
        let end = length.and_then(|n| offset.checked_add(n)).unwrap_or(0);
        let mut whole = read(0, end).await?;
        // Nothing read does not show that the offset was what failed, except
        // for a seek refused in an empty file (as above).
        if whole.is_empty() && !seek_refused {
            return ranged;
        }
        let start = usize::try_from(offset).map_or(whole.len(), |o| o.min(whole.len()));
        whole.drain(..start);
        Ok(whole)
    }

    /// Downloads `path` to the exact local file named, replacing it. For a
    /// name that came from the guest use [`SpacesdClient::download_under`],
    /// which checks it and never replaces. The bytes land in a fresh temp file
    /// next to `local` that is renamed over it only once the whole download
    /// verified, so a failed or interrupted download leaves any existing
    /// `local` untouched. On Unix a file it replaces keeps its permission
    /// bits; a new one is readable by its owner only (0600).
    pub async fn download_to_file(
        &self,
        path: &str,
        local: &Path,
        options: DownloadOptions,
    ) -> Result<DownloadResult> {
        let (tmp, mut f) = create_download_temp(local).await?;
        let written = async {
            let res = self.download_with(path, options, &mut f).await?;
            f.flush().await?;
            #[cfg(unix)]
            keep_permissions(&f, local).await?;
            f.sync_all().await?;
            drop(f);
            tokio::fs::rename(&tmp, local).await?;
            Ok::<_, Error>(res)
        }
        .await;
        if written.is_err() {
            let _ = tokio::fs::remove_file(&tmp).await;
        }
        written
    }

    /// Downloads `path` to the new file `rel` (`/`-separated) under the
    /// existing host folder `root`, creating the folders between them. `rel`
    /// may come from the guest: a name that is not a plain file name on every
    /// host is refused ([`crate::check_host_relative_path`]), a symlink below
    /// `root` is never followed and an existing file is never replaced. The
    /// file appears only once the whole download verified, readable by its
    /// owner only (0600) on Unix.
    pub async fn download_under(
        &self,
        path: &str,
        root: &Path,
        rel: &str,
        options: DownloadOptions,
    ) -> Result<DownloadResult> {
        let local = new_host_file_under(root, rel).await?;
        let (tmp, mut f) = create_download_temp(&local).await?;
        let written = async {
            let res = self.download_with(path, options, &mut f).await?;
            f.flush().await?;
            f.sync_all().await?;
            drop(f);
            publish_new(&tmp, &local).await?;
            Ok::<_, Error>(res)
        }
        .await;
        let _ = tokio::fs::remove_file(&tmp).await;
        written
    }

    /// Streams `path` into `sink`. On a dropped stream the download resumes
    /// at the next offset; each segment's SHA-256 is checked against the
    /// server's. A file that was replaced or cut short before the download
    /// resumed is an error: the parts would be of different contents.
    pub async fn download_with<S: DownloadSink>(
        &self,
        path: &str,
        options: DownloadOptions,
        sink: &mut S,
    ) -> Result<DownloadResult> {
        self.require_file_features(options.run_as.as_deref(), false)
            .await?;
        let policy = self.retry_policy();
        // One running hash of every byte: the first segment's digest is the
        // running one, so a download that never resumes hashes each byte
        // once; a resumed segment also keeps its own for the server's check.
        let mut total = Sha256::new();
        let mut received = 0u64;
        let mut sized = false;
        let mut version = FileVersion::default();
        let mut resumes = 0u32;
        let mut failures = 0u32;
        let end_limit = range_end(&options)?;
        let idle = self.inner.options.idle_timeout;
        // A sink that failed did not take its chunk: never resumed past it.
        let mut sink_failed = false;
        // A file big enough to be worth the bulk lane (a Linux VM on this
        // machine) moves through it: the first reply says how big the file
        // is, and small files never leave the network. Whatever the lane
        // does not deliver continues over the network below.
        #[cfg(unix)]
        // The bulk lane reads as cua-spacesd's own user: not for a read as
        // another user.
        let mut lane = self
            .bulk_lane()
            .filter(|_| options.run_as.as_deref().is_none_or(str::is_empty));
        loop {
            let offset = position(&options, received)?;
            let length = end_limit.map(|e| e - offset).unwrap_or(0);
            if end_limit.is_some() && length == 0 {
                break;
            }
            let req = pb::ReadFileRequest {
                path: path.to_string(),
                offset,
                length,
                chunk_size: options.chunk_size,
                compute_sha256: true,
                bulk_slot: 0,
                xattr_namespace: String::new(),
                run_as: options.run_as.clone().unwrap_or_default(),
            };
            #[cfg(unix)]
            let mut to_lane = false;
            let before = received;
            let outcome: Result<bool> = async {
                let mut stream = tokio::time::timeout(idle, self.filesystem().read_file(req))
                    .await
                    .map_err(|_| Error::Timeout(idle))??
                    .into_inner();
                let mut segment = (received > 0).then(Sha256::new);
                while let Some(msg) = next_message(&mut stream, idle).await? {
                    match msg.message {
                        Some(ReadMsg::Entry(e)) => {
                            version.check(&e)?;
                            let rest = e.size.saturating_sub(options.offset);
                            let want = end_limit.map_or(rest, |_| options.length.min(rest));
                            #[cfg(unix)]
                            if received == 0 && lane.is_some() && want >= cua_proto::bulk::MIN_BYTES
                            {
                                // Dropping the stream ends it; the lane takes over.
                                to_lane = true;
                                return Ok(true);
                            }
                            if !sized {
                                sized = true;
                                sink.size_hint(want);
                            }
                        }
                        None => {}
                        Some(ReadMsg::Chunk(c)) => {
                            let expected = position(&options, received)?;
                            if c.offset != expected {
                                return Err(Error::Protocol(format!(
                                    "chunk at {} but expected {expected}",
                                    c.offset
                                )));
                            }
                            // The chunk ends at an offset there is.
                            position(&options, received.saturating_add(c.data.len() as u64))?;
                            // Never more than was asked for.
                            let left = end_limit.map(|e| e - expected);
                            if left.is_some_and(|left| c.data.len() as u64 > left) {
                                return Err(Error::Protocol(format!(
                                    "the Space sent more than the {} bytes asked for",
                                    options.length
                                )));
                            }
                            if let Some(segment) = segment.as_mut() {
                                segment.update(&c.data);
                            }
                            total.update(&c.data);
                            received += c.data.len() as u64;
                            if let Some(p) = &options.progress {
                                p.store(received, Ordering::Relaxed);
                            }
                            if let Err(e) = sink.write(c.data.into()).await {
                                sink_failed = true;
                                return Err(e);
                            }
                        }
                        Some(ReadMsg::End(end)) => {
                            if !end.sha256.is_empty() {
                                let got = match segment.take() {
                                    Some(segment) => segment.finalize(),
                                    None => total.clone().finalize(),
                                };
                                verify(&end.sha256, &hex::encode(got))?;
                            }
                            return Ok(true);
                        }
                    }
                }
                Err(Error::Rpc(crate::error::ErrorDetails {
                    code: tonic::Code::Unavailable as i32,
                    message: "read stream ended without ReadFileEnd".into(),
                    metadata: Default::default(),
                }))
            }
            .await;
            #[cfg(unix)]
            if to_lane {
                let taken = lane.take().expect("the lane was seen");
                // An error is final: the sink lost a chunk, or the file is
                // no longer the one the download began with.
                if self
                    .bulk_pull(
                        &taken,
                        path,
                        &options,
                        sink,
                        &mut total,
                        &mut received,
                        &mut sized,
                        &mut version,
                    )
                    .await?
                {
                    break;
                }
                // Not (all) delivered: the network resumes from `received`.
                continue;
            }
            // Attempts are for a Space that sends nothing more: a long download
            // may be cut any number of times as long as it moves on.
            if received > before {
                failures = 0;
            }
            match outcome {
                Ok(_) => break,
                Err(e)
                    if !sink_failed && e.is_retryable() && failures + 1 < policy.max_attempts =>
                {
                    failures += 1;
                    resumes += 1;
                    tracing::debug!(received, error = %e, "download interrupted; resuming");
                    tokio::time::sleep(policy.backoff(failures)).await;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(DownloadResult {
            size: received,
            sha256: hex::encode(total.finalize()),
            resumes,
        })
    }

    /// Fails clearly when the guest's agent predates a file feature the call
    /// needs ([`RUN_AS_FEATURE`] for a `run_as` user, [`XATTR_FEATURE`] for
    /// `metadata`). Without this an older agent would ignore `run_as` and
    /// act as its own user. The typed file methods call it themselves; it
    /// is public for raw requests.
    pub async fn require_file_features(&self, run_as: Option<&str>, metadata: bool) -> Result<()> {
        if run_as.is_some_and(|u| !u.is_empty()) {
            self.require_feature(
                RUN_AS_FEATURE,
                "acting as another user needs a cua-spacesd with fs.run_as",
            )
            .await?;
        }
        if metadata {
            self.require_feature(
                XATTR_FEATURE,
                "file metadata needs a cua-spacesd with fs.xattr",
            )
            .await?;
        }
        Ok(())
    }

    async fn require_feature(&self, feature: &str, older: &str) -> Result<()> {
        let capabilities = self.capabilities().await?;
        let message = match capabilities.features.iter().find(|f| f.name == feature) {
            Some(f) if f.supported => return Ok(()),
            Some(f) if !f.limitation.is_empty() => printable(&f.limitation),
            Some(_) => format!("{feature} is not supported on this guest"),
            None => format!(
                "{older} (this guest runs cua-spacesd {}); use an image with a newer agent",
                printable(&capabilities.version)
            ),
        };
        Err(Error::FeatureUnsupported {
            feature: feature.into(),
            details: ErrorDetails {
                code: tonic::Code::FailedPrecondition as i32,
                message,
                metadata: Default::default(),
            },
        })
    }

    /// `Stat`.
    pub async fn stat(&self, path: &str) -> Result<pb::EntryInfo> {
        self.stat_with(path, false, &FileAccess::default()).await
    }

    /// `Stat` as `access.run_as`, reporting `EntryInfo.metadata` under
    /// `access.xattr_namespace`. `no_follow` reports a symbolic link itself.
    pub async fn stat_with(
        &self,
        path: &str,
        no_follow: bool,
        access: &FileAccess,
    ) -> Result<pb::EntryInfo> {
        self.require_file_features(access.run_as.as_deref(), false)
            .await?;
        self.call(self.filesystem().stat(pb::StatRequest {
            path: path.into(),
            no_follow_symlinks: no_follow,
            xattr_namespace: access.namespace_string(),
            run_as: access.run_as_string(),
        }))
        .await?
        .entry
        .ok_or_else(|| Error::Protocol("Stat without entry".into()))
    }

    /// `ListDir` (all pages).
    pub async fn list_dir(&self, path: &str, depth: u32) -> Result<Vec<pb::EntryInfo>> {
        self.list_dir_with(path, depth, &FileAccess::default())
            .await
    }

    /// `ListDir` (all pages) as `access.run_as`.
    pub async fn list_dir_with(
        &self,
        path: &str,
        depth: u32,
        access: &FileAccess,
    ) -> Result<Vec<pb::EntryInfo>> {
        self.require_file_features(access.run_as.as_deref(), false)
            .await?;
        let mut out = Vec::new();
        let mut token = String::new();
        loop {
            let resp = self
                .long_call(self.filesystem().list_dir(pb::ListDirRequest {
                    path: path.into(),
                    depth,
                    include_hidden: true,
                    page_size: 0,
                    page_token: token.clone(),
                    xattr_namespace: access.namespace_string(),
                    run_as: access.run_as_string(),
                }))
                .await?;
            let empty = resp.entries.is_empty();
            out.extend(resp.entries);
            if out.len() > MAX_LISTED_ENTRIES {
                return Err(Error::Protocol(format!(
                    "the Space listed more than {MAX_LISTED_ENTRIES} entries"
                )));
            }
            if resp.next_page_token.is_empty() {
                return Ok(out);
            }
            // The next page starts after this one's entries: with none, or
            // with the same start, the listing never ends.
            if empty || resp.next_page_token == token {
                return Err(Error::Protocol(
                    "the Space's directory listing does not advance".into(),
                ));
            }
            token = resp.next_page_token;
        }
    }

    /// `MakeDir` with parents.
    pub async fn make_dir(&self, path: &str) -> Result<pb::EntryInfo> {
        self.make_dir_with(path, &FileAccess::default()).await
    }

    /// `MakeDir` with parents as `access.run_as` (the new directories are
    /// owned by that user).
    pub async fn make_dir_with(&self, path: &str, access: &FileAccess) -> Result<pb::EntryInfo> {
        self.require_file_features(access.run_as.as_deref(), false)
            .await?;
        self.call(self.filesystem().make_dir(pb::MakeDirRequest {
            path: path.into(),
            parents: true,
            mode: 0,
            run_as: access.run_as_string(),
        }))
        .await?
        .entry
        .ok_or_else(|| Error::Protocol("MakeDir without entry".into()))
    }

    /// `Remove`.
    pub async fn remove(&self, path: &str, recursive: bool) -> Result<()> {
        self.remove_with(path, recursive, &FileAccess::default())
            .await
    }

    /// `Remove` as `access.run_as`.
    pub async fn remove_with(
        &self,
        path: &str,
        recursive: bool,
        access: &FileAccess,
    ) -> Result<()> {
        self.require_file_features(access.run_as.as_deref(), false)
            .await?;
        self.long_call(self.filesystem().remove(pb::RemoveRequest {
            path: path.into(),
            recursive,
            missing_ok: false,
            run_as: access.run_as_string(),
        }))
        .await?;
        Ok(())
    }

    /// `Move`: renames `source` to `destination` as `access.run_as`.
    /// `overwrite` replaces an existing destination; `create_parents` makes
    /// its missing parent directories.
    pub async fn move_path(
        &self,
        source: &str,
        destination: &str,
        overwrite: bool,
        create_parents: bool,
        access: &FileAccess,
    ) -> Result<pb::EntryInfo> {
        self.require_file_features(access.run_as.as_deref(), false)
            .await?;
        self.long_call(self.filesystem().r#move(pb::MoveRequest {
            source: source.into(),
            destination: destination.into(),
            overwrite,
            create_parents,
            run_as: access.run_as_string(),
        }))
        .await?
        .entry
        .ok_or_else(|| Error::Protocol("Move without entry".into()))
    }
}

/// Creates `path` exclusively (never an existing file or symlink). On Unix
/// only its owner can open it, from the moment it exists.
pub(crate) async fn create_private(path: &Path) -> std::io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path).await
}

/// Gives the finished download `f` the permission bits of the regular file at
/// `local` it is about to replace. Nothing there, or a symlink (the rename
/// replaces the link, not its target), leaves `f` private. Set-id bits are not
/// carried over to new contents.
#[cfg(unix)]
async fn keep_permissions(f: &tokio::fs::File, local: &Path) -> Result<()> {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let old = match tokio::fs::symlink_metadata(local).await {
        Ok(old) if old.is_file() => old,
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let mut mode = old.permissions().mode() & 0o777;
    // Group bits are meant for the old file's group, not for whichever one
    // the new file got.
    if f.metadata().await?.gid() != old.gid() {
        let file = f.try_clone().await?.into_std().await;
        let gid = old.gid();
        let moved =
            tokio::task::spawn_blocking(move || std::os::unix::fs::fchown(&file, None, Some(gid)))
                .await
                .map_err(std::io::Error::other)?;
        if moved.is_err() {
            mode &= !0o070;
        }
    }
    f.set_permissions(std::fs::Permissions::from_mode(mode))
        .await?;
    Ok(())
}

/// A fresh, exclusively created temp file beside `local` (never an existing
/// file or symlink) for a download to fill.
async fn create_download_temp(local: &Path) -> Result<(PathBuf, tokio::fs::File)> {
    let dir = match local.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let mut last = None;
    for _ in 0..16 {
        // Not named after `local`: a name near the filesystem's limit leaves
        // no room for a suffix.
        let tmp = dir.join(format!(".cua-dl-{:016x}.part", rand::random::<u64>()));
        match create_private(&tmp).await {
            Ok(f) => return Ok((tmp, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e.into()),
        }
    }
    Err(last
        .unwrap_or_else(|| std::io::Error::other("no free temp name"))
        .into())
}

/// Destination of a download.
pub trait DownloadSink: Send {
    /// Appends one chunk.
    fn write(&mut self, chunk: Bytes) -> impl std::future::Future<Output = Result<()>> + Send;

    /// How many bytes the download carries (from the file's entry), before
    /// the first chunk.
    fn size_hint(&mut self, _bytes: u64) {}
}

impl DownloadSink for Vec<u8> {
    async fn write(&mut self, chunk: Bytes) -> Result<()> {
        self.extend_from_slice(&chunk);
        Ok(())
    }

    fn size_hint(&mut self, bytes: u64) {
        // Bounded: a file that grows while it is read still works, and a
        // huge one is not reserved in one piece.
        self.reserve(bytes.min(1 << 30) as usize);
    }
}

impl DownloadSink for tokio::fs::File {
    async fn write(&mut self, chunk: Bytes) -> Result<()> {
        self.write_all(&chunk).await?;
        Ok(())
    }
}

/// The file a download began with, to tell whether the path still holds it
/// when it is opened again.
#[derive(Default)]
pub(crate) struct FileVersion(Option<(u64, Option<pbjson_types::Timestamp>)>);

impl FileVersion {
    /// Fails when `now` is not the file seen first: it is shorter, or as long
    /// but written since. One that grew (a log) still begins with the same
    /// bytes. A size of 0 says nothing: files the kernel makes up have none.
    pub(crate) fn check(&mut self, now: &pb::EntryInfo) -> Result<()> {
        let (size, modified_at) = self.0.get_or_insert((now.size, now.modified_at));
        if now.size < *size || (now.size == *size && *size > 0 && now.modified_at != *modified_at) {
            return Err(Error::Protocol(format!(
                "{} changed while it was being downloaded; download it again",
                printable(&now.path)
            )));
        }
        Ok(())
    }
}

/// A download kept in memory, up to the client's limit.
struct InMemory<'a> {
    client: &'a SpacesdClient,
    bytes: Vec<u8>,
}

impl DownloadSink for InMemory<'_> {
    async fn write(&mut self, chunk: Bytes) -> Result<()> {
        self.client
            .check_collected((self.bytes.len() + chunk.len()) as u64)?;
        DownloadSink::write(&mut self.bytes, chunk).await
    }

    fn size_hint(&mut self, bytes: u64) {
        self.bytes
            .size_hint(bytes.min(self.client.inner.options.max_collected_bytes));
    }
}

/// Awaits `work` for as long as `moved` keeps changing: [`Error::Timeout`]
/// after `idle` without a change.
async fn while_moving<F: Future>(work: F, moved: &AtomicU64, idle: Duration) -> Result<F::Output> {
    tokio::pin!(work);
    let mut last = moved.load(Ordering::Relaxed);
    loop {
        if let Ok(done) = tokio::time::timeout(idle, &mut work).await {
            return Ok(done);
        }
        let now = moved.load(Ordering::Relaxed);
        if now == last {
            return Err(Error::Timeout(idle));
        }
        last = now;
    }
}

/// Up to `len` bytes from where `f` is (short only at its end).
async fn read_chunk(f: &mut tokio::fs::File, len: usize) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    let mut filled = 0;
    while filled < len {
        let n = f.read(&mut buf[filled..]).await?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.truncate(filled);
    Ok(buf)
}

/// The offset in the file after `received` bytes of the download.
pub(crate) fn position(options: &DownloadOptions, received: u64) -> Result<u64> {
    options
        .offset
        .checked_add(received)
        .ok_or_else(|| Error::Protocol("the download goes past the largest offset".into()))
}

fn is_invalid_argument(e: &Error) -> bool {
    matches!(e, Error::Rpc(d) if d.code == tonic::Code::InvalidArgument as i32)
}

/// Where the asked range ends, if it does.
fn range_end(options: &DownloadOptions) -> Result<Option<u64>> {
    if options.length == 0 {
        return Ok(None);
    }
    let end = options.offset.checked_add(options.length);
    end.map(Some)
        .ok_or_else(|| Error::Protocol("the download range is too large".into()))
}

/// The next message of `stream`, or [`Error::Timeout`] after `idle` without
/// one.
pub(crate) async fn next_message<T>(
    stream: &mut tonic::Streaming<T>,
    idle: Duration,
) -> Result<Option<T>> {
    match tokio::time::timeout(idle, stream.message()).await {
        Ok(message) => Ok(message?),
        Err(_) => Err(Error::Timeout(idle)),
    }
}

pub(crate) fn verify(expected: &str, actual: &str) -> Result<()> {
    if expected.eq_ignore_ascii_case(actual) {
        Ok(())
    } else {
        Err(Error::ChecksumMismatch {
            expected: expected.to_string(),
            actual: actual.to_string(),
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn mode(path: &Path) -> u32 {
        let meta = std::fs::symlink_metadata(path).unwrap();
        meta.permissions().mode() & 0o7777
    }

    #[tokio::test]
    async fn a_download_temp_file_is_private_from_creation() {
        let dir = tempfile::tempdir().unwrap();
        let (tmp, _f) = create_download_temp(&dir.path().join("out")).await.unwrap();
        assert_eq!(mode(&tmp), 0o600);
    }

    #[tokio::test]
    async fn only_a_replaced_regular_file_passes_its_mode_on() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("out");
        let link = dir.path().join("link");
        std::fs::write(&local, "old").unwrap();
        std::os::unix::fs::symlink(&local, &link).unwrap();
        for (old, new) in [
            (0o600, 0o600),
            (0o755, 0o755),
            (0o444, 0o444),
            (0o4755, 0o755),
        ] {
            std::fs::set_permissions(&local, std::fs::Permissions::from_mode(old)).unwrap();
            let (tmp, f) = create_download_temp(&local).await.unwrap();
            for other in [&link, &dir.path().join("missing"), &dir.path().into()] {
                keep_permissions(&f, other).await.unwrap();
                assert_eq!(mode(&tmp), 0o600, "{other:?}");
            }
            keep_permissions(&f, &local).await.unwrap();
            assert_eq!(mode(&tmp), new, "{old:o}");
        }
    }
}
