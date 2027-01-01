// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `FilesystemService`: metadata, directory operations, watches, chunked
//! reads and writes, resumable uploads and signed URLs.

pub mod offworker;
pub mod paths;
pub mod relay_write;
mod relocate;
pub mod runas;
pub mod watch;
pub mod write;
pub mod xattr;

pub(crate) use relocate::rename_new;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use cua_proto::env::v1::filesystem_service_server::{FilesystemService, FilesystemServiceServer};
use cua_proto::env::v1::read_file_response::Message as ReadMessage;
use cua_proto::env::v1::watch_dir_response::Message as WatchMessageProto;
use cua_proto::env::v1::write_file_request::Message as WriteMessage;
use cua_proto::env::v1::*;
use futures_util::Stream;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Code, Request, Response, Status, Streaming};

use crate::config::{MAX_CHUNK_BYTES, PREFERRED_CHUNK_BYTES};

/// The permission bits a remote caller may set on a file or directory it
/// writes: read, write and execute only. Set-user-ID, set-group-ID and sticky
/// bits are dropped, so a write never creates a file that runs with the
/// daemon's identity.
pub(crate) fn remote_mode(mode: u32) -> u32 {
    mode & 0o777
}
use crate::context::ServerContext;
use crate::error::{io_status, session_not_found, status, StatusBuilder};
use crate::util::{duration, hex_digest, random_id, timestamp};

use paths::entry_info_with_metadata;
use relay_write::RelayedWrite;
use runas::{Acting, HelperClient, RunAs};
use write::{AtomicWriter, WriteTarget};
use xattr::Attributes;

/// Mode of a new directory when none is asked for, less the umask.
const DEFAULT_DIR_MODE: u32 = 0o755;
/// Default lifetime of a partial upload without progress.
pub const UPLOAD_DEFAULT_TTL: Duration = Duration::from_secs(60 * 60);
/// Longest partial-upload lifetime.
pub const UPLOAD_MAX_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// Buffered watchers not polled for this long are removed.
pub const WATCHER_IDLE_TTL: Duration = Duration::from_secs(5 * 60);

struct Upload {
    path: PathBuf,
    header: WriteFileHeader,
    writer: Option<AtomicWriter>,
    ttl: Duration,
    expires: Instant,
}

/// Resolves paths against the `Init` defaults.
#[derive(Clone)]
pub struct PathResolver {
    ctx: ServerContext,
}

impl PathResolver {
    /// Creates a resolver.
    pub fn new(ctx: ServerContext) -> Self {
        Self { ctx }
    }

    /// Home of the acting (`Init` default) user.
    pub fn home(&self) -> PathBuf {
        let init = self.ctx.init_state();
        if let Some(user) = init.default_user.as_deref() {
            if let Ok(info) = crate::process::spawn::lookup_user(user) {
                return info.home;
            }
        }
        crate::config::home_dir().unwrap_or_else(|| PathBuf::from("/"))
    }

    /// Resolves a request path for a request that acts as `user`: `~` and
    /// relative paths without an `Init` working directory resolve against
    /// that user's home.
    pub fn resolve_for(
        &self,
        user: &crate::process::spawn::UserInfo,
        path: &str,
    ) -> Result<PathBuf, Status> {
        if path.is_empty() {
            return Err(crate::error::invalid("path is required"));
        }
        if path.contains('\0') {
            return Err(crate::error::invalid("path contains NUL"));
        }
        let init = self.ctx.init_state();
        Ok(paths::expand(
            path,
            &user.home,
            init.default_workdir.as_deref(),
        ))
    }

    /// Resolves a request path. Empty paths are rejected.
    pub fn resolve(&self, path: &str) -> Result<PathBuf, Status> {
        if path.is_empty() {
            return Err(crate::error::invalid("path is required"));
        }
        if path.contains('\0') {
            return Err(crate::error::invalid("path contains NUL"));
        }
        let init = self.ctx.init_state();
        Ok(paths::expand(
            path,
            &self.home(),
            init.default_workdir.as_deref(),
        ))
    }
}

/// Shared filesystem state.
pub struct FsState {
    ctx: ServerContext,
    resolver: PathResolver,
    uploads: Mutex<HashMap<String, Arc<tokio::sync::Mutex<Upload>>>>,
    watchers: Mutex<HashMap<String, Arc<watch::BufferedWatcher>>>,
    runas: RunAs,
}

impl FsState {
    /// Creates the state and its expiry sweeper.
    pub fn new(ctx: ServerContext) -> Arc<Self> {
        let state = Arc::new(Self {
            resolver: PathResolver::new(ctx.clone()),
            runas: RunAs::new(ctx.clone()),
            ctx,
            uploads: Mutex::new(HashMap::new()),
            watchers: Mutex::new(HashMap::new()),
        });
        let weak = Arc::downgrade(&state);
        let shutdown = state.ctx.shutdown_token();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(30));
            loop {
                tokio::select! {
                    _ = tick.tick() => {}
                    _ = shutdown.cancelled() => return,
                }
                let Some(state) = weak.upgrade() else { return };
                state.sweep().await;
            }
        });
        state
    }

    /// Path resolver.
    pub fn resolver(&self) -> &PathResolver {
        &self.resolver
    }

    /// The helpers that act as other users (`run_as`).
    pub fn runas(&self) -> &RunAs {
        &self.runas
    }

    async fn sweep(&self) {
        let uploads: Vec<(String, Arc<tokio::sync::Mutex<Upload>>)> = self
            .uploads
            .lock()
            .expect("uploads lock")
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (id, upload) in uploads {
            // Locked: in use, so not abandoned. Its file system may be stuck,
            // and nothing else here may wait for that.
            let Ok(mut guard) = upload.try_lock() else {
                continue;
            };
            if guard.expires <= Instant::now() {
                if let Some(writer) = guard.writer.take() {
                    writer.abort().await;
                }
                self.uploads.lock().expect("uploads lock").remove(&id);
                tracing::debug!(upload = %id, "expired partial upload removed");
            }
        }
        self.watchers
            .lock()
            .expect("watchers lock")
            .retain(|_, w| w.idle() < WATCHER_IDLE_TTL);
        self.runas.sweep().await;
    }

    fn upload(&self, id: &str) -> Result<Arc<tokio::sync::Mutex<Upload>>, Status> {
        self.uploads
            .lock()
            .expect("uploads lock")
            .get(id)
            .cloned()
            .ok_or_else(|| session_not_found("upload", id))
    }
}

/// The gRPC service.
#[derive(Clone)]
pub struct FilesystemServiceImpl {
    state: Arc<FsState>,
}

/// Reads `len` bytes out of bulk slot `slot - 1`.
async fn bulk_fetch(slot: u32, len: u64) -> Result<(u64, crate::bulk::AlignedBuf), Status> {
    let disk = crate::bulk::current().ok_or_else(no_bulk_lane)?;
    if slot > disk.header().slots || len > disk.header().slot_bytes {
        return Err(crate::error::invalid("bulk slot or length out of range"));
    }
    let buf = tokio::task::spawn_blocking(move || disk.fetch(slot - 1, len))
        .await
        .map_err(|e| crate::error::internal(e.to_string()))?
        .map_err(|e| crate::error::internal(format!("bulk lane: {e}")))?;
    Ok((len, buf))
}

fn no_bulk_lane() -> Status {
    status(
        Code::FailedPrecondition,
        ErrorReason::FeatureUnsupported,
        "this guest has no bulk lane",
    )
}

impl FilesystemServiceImpl {
    /// `ReadFile` through a bulk slot: stages the range, then the stream
    /// holds the entry and the end (byte count and digest) but no chunks.
    async fn read_file_bulk(
        &self,
        path: &Path,
        meta: &std::fs::Metadata,
        body: &ReadFileRequest,
    ) -> Result<Response<<Self as FilesystemService>::ReadFileStream>, Status> {
        let disk = crate::bulk::current().ok_or_else(no_bulk_lane)?;
        let slot = body.bulk_slot;
        if body.length == 0 || body.length > disk.header().slot_bytes || slot > disk.header().slots
        {
            return Err(crate::error::invalid(
                "a bulk read needs a length within a slot and a slot of the lane",
            ));
        }
        // Opened (and closed) on a blocking thread: the path can be on the
        // Cua Volume, which this runtime serves itself.
        let (offset, length) = (body.offset, body.length);
        // Like the streamed read: the file's metadata in the namespace asked for.
        let namespace = xattr::namespace(&body.xattr_namespace)?;
        let (open_path, meta) = (path.to_path_buf(), meta.clone());
        let (staged, sha, entry) = tokio::task::spawn_blocking(move || {
            let file = paths::open_for_read(&open_path)?;
            let (staged, sha) = disk
                .stage(&file, offset, length, slot - 1)
                .map_err(|e| crate::error::internal(format!("bulk lane: {e}")))?;
            let entry = entry_info_with_metadata(&open_path, &meta, &namespace, true);
            Ok::<_, Status>((staged, sha, entry))
        })
        .await
        .map_err(|e| crate::error::internal(e.to_string()))??;
        let messages = vec![
            Ok(ReadFileResponse {
                message: Some(ReadMessage::Entry(entry)),
            }),
            Ok(ReadFileResponse {
                message: Some(ReadMessage::End(ReadFileEnd {
                    bytes_read: staged,
                    sha256: sha,
                })),
            }),
        ];
        Ok(Response::new(Box::pin(tokio_stream::iter(messages))))
    }

    /// Creates the service.
    pub fn new(state: Arc<FsState>) -> Self {
        Self { state }
    }

    /// Tonic server with the driver's message limits.
    pub fn into_server(self) -> FilesystemServiceServer<Self> {
        FilesystemServiceServer::new(self)
            .max_decoding_message_size(crate::config::MAX_MESSAGE_BYTES as usize)
            .max_encoding_message_size(crate::config::MAX_MESSAGE_BYTES as usize)
    }

    fn resolve(&self, path: &str) -> Result<PathBuf, Status> {
        self.state.resolver.resolve(path)
    }

    /// Resolves `path` for a caller: a viewer ticket may only touch its
    /// grant's `files_root` (symlinks included).
    async fn resolve_as(
        &self,
        viewer: Option<&crate::auth::ViewerGrant>,
        path: &str,
    ) -> Result<PathBuf, Status> {
        let resolved = self.resolve(path)?;
        match viewer {
            None => Ok(resolved),
            // On a blocking thread: the path can be on the Cua Volume.
            Some(grant) => {
                let grant = grant.clone();
                tokio::task::spawn_blocking(move || confine(&grant, resolved))
                    .await
                    .map_err(|e| crate::error::internal(e.to_string()))?
            }
        }
    }

    /// Resolves who a request acts as and its path. A viewer ticket may not
    /// use `run_as`.
    async fn acting_path(
        &self,
        viewer: Option<&crate::auth::ViewerGrant>,
        run_as: &str,
        path: &str,
    ) -> Result<(Acting, PathBuf), Status> {
        if !run_as.is_empty() && viewer.is_some() {
            return Err(StatusBuilder::new(
                Code::PermissionDenied,
                ErrorReason::PermissionDenied,
                "viewer ticket: run_as is not allowed",
            )
            .build());
        }
        let acting = self.state.runas.acting(run_as).await?;
        let path = match &acting {
            Acting::Own(None) => self.resolve_as(viewer, path).await?,
            Acting::Own(Some(user)) | Acting::Other(user, _) => {
                self.state.resolver.resolve_for(user, path)?
            }
        };
        Ok((acting, path))
    }
}

/// Answers `BeginUpload` for an upload that was already begun.
async fn resume_upload(
    existing: &tokio::sync::Mutex<Upload>,
    upload_id: String,
    path: &Path,
) -> Result<Response<BeginUploadResponse>, Status> {
    let mut upload = existing.lock().await;
    if upload.path != path {
        return Err(StatusBuilder::new(
            Code::FailedPrecondition,
            ErrorReason::Unspecified,
            format!("upload id {upload_id:?} is in use for another path"),
        )
        .build());
    }
    upload.expires = Instant::now() + upload.ttl;
    let received = upload.writer.as_ref().map(|w| w.written()).unwrap_or(0);
    Ok(Response::new(BeginUploadResponse {
        upload_id,
        received_bytes: received,
        max_chunk_bytes: MAX_CHUNK_BYTES,
        expires_at: Some(timestamp(SystemTime::now() + upload.ttl)),
    }))
}

/// Keeps a viewer inside its grant's `files_root`: the lexical path must be
/// under the root, and so must the canonical form of its deepest existing
/// ancestor (a symlink inside the root cannot lead out of it). Blocking.
pub fn confine(grant: &crate::auth::ViewerGrant, path: PathBuf) -> Result<PathBuf, Status> {
    #[cfg(test)]
    offworker::testing::blocks();
    let denied = |why: &str| {
        StatusBuilder::new(
            Code::PermissionDenied,
            ErrorReason::PermissionDenied,
            format!("viewer ticket: {why}"),
        )
        .build()
    };
    let Some(root) = grant.files_root.as_deref().map(Path::new) else {
        return Err(denied("no file access was granted"));
    };
    if !path.starts_with(root) {
        return Err(denied(&format!(
            "{} is outside {}",
            path.display(),
            root.display()
        )));
    }
    let mut probe = path.as_path();
    loop {
        match std::fs::canonicalize(probe) {
            Ok(real) => {
                if !real.starts_with(root) {
                    return Err(denied(&format!(
                        "{} leaves {}",
                        path.display(),
                        root.display()
                    )));
                }
                break;
            }
            // Something is there that does not resolve, such as a symlink to
            // a file that does not exist yet: opening it for writing would
            // create that file, wherever it is.
            Err(_) if std::fs::symlink_metadata(probe).is_ok() => {
                return Err(denied(&format!("{} does not resolve", probe.display())));
            }
            Err(_) => match probe.parent() {
                Some(parent) => probe = parent,
                None => break,
            },
        }
    }
    Ok(path)
}

fn write_mode(value: i32) -> Result<WriteMode, Status> {
    match WriteMode::try_from(value) {
        Ok(WriteMode::Unspecified) => Ok(WriteMode::Overwrite),
        Ok(mode) => Ok(mode),
        Err(_) => Err(crate::error::invalid("unknown write mode")),
    }
}

fn target_for(path: PathBuf, header: &WriteFileHeader) -> Result<WriteTarget, Status> {
    let mut target = WriteTarget::new(
        path,
        write_mode(header.mode)?,
        remote_mode(header.permissions),
        header.create_parents,
    );
    target.attributes = Attributes::from_request(&header.xattr_namespace, &header.metadata)?;
    Ok(target)
}

fn chunk_too_large(len: usize, max: u32) -> Option<Status> {
    (len > max as usize).then(|| {
        StatusBuilder::new(
            Code::InvalidArgument,
            ErrorReason::LimitExceeded,
            format!("chunk of {len} bytes exceeds the {max}-byte limit"),
        )
        .build()
    })
}

/// Arms a watch of `path` on a blocking thread: a recursive one walks the
/// whole tree, which can be large or on the Cua Volume.
async fn arm_off_worker<T: Send + 'static>(
    path: &Path,
    arm: impl FnOnce() -> notify::Result<T> + Send + 'static,
) -> Result<T, Status> {
    tokio::task::spawn_blocking(arm)
        .await
        .map_err(|e| crate::error::internal(e.to_string()))?
        .map_err(|e| {
            crate::error::unsupported("fs_watch", format!("cannot watch {}: {e}", path.display()))
        })
}

/// Creates the directory `path` with the permission bits `mode` (0: the
/// default). With `parents`, missing parents are created too, as `mkdir -p -m`
/// does: `mode` is for `path` alone. A private or read-only directory would
/// otherwise close its new parents to others, or to the next level. Blocking.
fn create_dir(path: &Path, parents: bool, mode: u32) -> std::io::Result<()> {
    let builder = |mode: u32| {
        #[allow(unused_mut)]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, mode);
        #[cfg(not(unix))]
        let _ = mode;
        builder
    };
    if parents {
        if let Some(parent) = path.parent() {
            builder(DEFAULT_DIR_MODE).recursive(true).create(parent)?;
        }
    }
    let mode = match mode {
        0 => DEFAULT_DIR_MODE,
        mode => remote_mode(mode),
    };
    match builder(mode).create(path) {
        // Made by someone else meanwhile.
        Err(_) if parents && path.is_dir() => Ok(()),
        made => made,
    }
}

async fn stat(path: &Path, follow: bool, namespace: &str) -> Result<EntryInfo, Status> {
    let meta = if follow {
        tokio::fs::metadata(path).await
    } else {
        tokio::fs::symlink_metadata(path).await
    }
    .map_err(|e| io_status(&e, path))?;
    let (path, namespace) = (path.to_path_buf(), namespace.to_owned());
    tokio::task::spawn_blocking(move || entry_info_with_metadata(&path, &meta, &namespace, follow))
        .await
        .map_err(|e| crate::error::internal(e.to_string()))
}

/// Where a page of a listing ended: the names that lead from the listed
/// directory to the last entry, so the next page goes straight there instead
/// of walking everything before it again.
#[derive(Debug, Default, PartialEq, Eq)]
struct ListPosition(Vec<Vec<u8>>);

impl ListPosition {
    fn of(entry: &Path, root: &Path) -> Self {
        let relative = entry.strip_prefix(root).unwrap_or(entry);
        Self(
            relative
                .iter()
                .map(|name| name.as_encoded_bytes().to_vec())
                .collect(),
        )
    }

    /// The names, each after a `/`, in base64: a name need not be UTF-8.
    fn token(&self) -> String {
        let mut path = Vec::new();
        for name in &self.0 {
            path.push(b'/');
            path.extend_from_slice(name);
        }
        URL_SAFE_NO_PAD.encode(path)
    }

    fn parse(token: &str) -> Option<Self> {
        let path = URL_SAFE_NO_PAD.decode(token).ok()?;
        let names = path.strip_prefix(b"/")?;
        Some(Self(
            names.split(|b| *b == b'/').map(<[u8]>::to_vec).collect(),
        ))
    }
}

/// Depth-first listing, directories before their contents, sorted by name:
/// the `take` entries that follow `after`, and where they end if more follow.
fn list_dir_blocking(
    root: &Path,
    depth: u32,
    include_hidden: bool,
    after: &ListPosition,
    take: usize,
    namespace: &str,
) -> std::io::Result<(Vec<EntryInfo>, Option<ListPosition>)> {
    struct Walk<'a> {
        namespace: &'a str,
        max_depth: u32,
        include_hidden: bool,
        take: usize,
        out: Vec<EntryInfo>,
        last: PathBuf,
        more: bool,
    }
    impl Walk<'_> {
        /// `after` leads from `dir` to the last entry already listed; it is
        /// empty when nothing in `dir` was.
        fn visit(&mut self, dir: &Path, level: u32, after: &[Vec<u8>]) -> std::io::Result<()> {
            let (reached, below) = match after.split_first() {
                Some((name, below)) => (Some(name.as_slice()), below),
                None => (None, after),
            };
            let mut names: Vec<_> = std::fs::read_dir(dir)?
                .filter_map(|child| Some(child.ok()?.file_name()))
                .filter(|name| reached.is_none_or(|reached| name.as_encoded_bytes() >= reached))
                .collect();
            names.sort_unstable();
            for name in names {
                if self.more {
                    return Ok(());
                }
                if !self.include_hidden && name.to_string_lossy().starts_with('.') {
                    continue;
                }
                let path = dir.join(&name);
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                // Listed already, but what is below it may not be.
                let listed = reached == Some(name.as_encoded_bytes());
                if !listed {
                    if self.out.len() == self.take {
                        self.more = true;
                        return Ok(());
                    }
                    self.out.push(entry_info_with_metadata(
                        &path,
                        &meta,
                        self.namespace,
                        false,
                    ));
                    self.last.clone_from(&path);
                }
                if meta.is_dir() && level < self.max_depth {
                    // Unreadable subdirectories are listed but not descended.
                    let _ = self.visit(&path, level + 1, if listed { below } else { &[] });
                }
            }
            Ok(())
        }
    }
    let mut walk = Walk {
        namespace,
        max_depth: depth.max(1),
        include_hidden,
        take,
        out: Vec::new(),
        last: PathBuf::new(),
        more: false,
    };
    walk.visit(root, 1, &after.0)?;
    let end = walk.more.then(|| ListPosition::of(&walk.last, root));
    Ok((walk.out, end))
}

type BoxStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

/// A helper's stream, with the helper in use until it is dropped.
fn relayed<T: Send + 'static>(client: HelperClient, stream: Streaming<T>) -> BoxStream<T> {
    use futures_util::StreamExt as _;
    Box::pin(stream.map(move |message| {
        let _in_use = &client;
        message
    }))
}

#[tonic::async_trait]
impl FilesystemService for FilesystemServiceImpl {
    type WatchDirStream = BoxStream<WatchDirResponse>;
    type ReadFileStream = BoxStream<ReadFileResponse>;

    async fn stat(&self, request: Request<StatRequest>) -> Result<Response<StatResponse>, Status> {
        let viewer = crate::auth::caller(&request).viewer;
        let mut body = request.into_inner();
        let (acting, path) = self
            .acting_path(viewer.as_deref(), &body.run_as, &body.path)
            .await?;
        if let Acting::Other(_, mut client) = acting {
            body.path = path.display().to_string();
            body.run_as.clear();
            return client.stat(body).await;
        }
        let namespace = xattr::namespace(&body.xattr_namespace)?;
        Ok(Response::new(StatResponse {
            entry: Some(stat(&path, !body.no_follow_symlinks, &namespace).await?),
        }))
    }

    async fn list_dir(
        &self,
        request: Request<ListDirRequest>,
    ) -> Result<Response<ListDirResponse>, Status> {
        let viewer = crate::auth::caller(&request).viewer;
        let mut body = request.into_inner();
        let (acting, path) = self
            .acting_path(viewer.as_deref(), &body.run_as, &body.path)
            .await?;
        if let Acting::Other(_, mut client) = acting {
            body.path = path.display().to_string();
            body.run_as.clear();
            return client.list_dir(body).await;
        }
        let namespace = xattr::namespace(&body.xattr_namespace)?;
        let meta = tokio::fs::metadata(&path)
            .await
            .map_err(|e| io_status(&e, &path))?;
        if !meta.is_dir() {
            return Err(status(
                Code::FailedPrecondition,
                ErrorReason::NotADirectory,
                format!("{}: not a directory", path.display()),
            ));
        }
        let page_size = match body.page_size {
            0 => 1000,
            n => n.min(10_000),
        } as usize;
        let after = if body.page_token.is_empty() {
            ListPosition::default()
        } else {
            ListPosition::parse(&body.page_token)
                .ok_or_else(|| crate::error::invalid("invalid page_token"))?
        };
        let root = path.clone();
        let (entries, end) = tokio::task::spawn_blocking(move || {
            list_dir_blocking(
                &root,
                body.depth,
                body.include_hidden,
                &after,
                page_size,
                &namespace,
            )
        })
        .await
        .map_err(|e| crate::error::internal(e.to_string()))?
        .map_err(|e| io_status(&e, &path))?;
        Ok(Response::new(ListDirResponse {
            entries,
            next_page_token: end.map(|end| end.token()).unwrap_or_default(),
        }))
    }

    async fn make_dir(
        &self,
        request: Request<MakeDirRequest>,
    ) -> Result<Response<MakeDirResponse>, Status> {
        let viewer = crate::auth::caller(&request).viewer;
        let mut body = request.into_inner();
        let (acting, path) = self
            .acting_path(viewer.as_deref(), &body.run_as, &body.path)
            .await?;
        if let Acting::Other(_, mut client) = acting {
            body.path = path.display().to_string();
            body.run_as.clear();
            return client.make_dir(body).await;
        }
        match tokio::fs::metadata(&path).await {
            Ok(meta) if meta.is_dir() => {
                return Ok(Response::new(MakeDirResponse {
                    entry: Some(stat(&path, true, xattr::DEFAULT_NAMESPACE).await?),
                    created: false,
                }))
            }
            Ok(_) => {
                return Err(StatusBuilder::new(
                    Code::AlreadyExists,
                    ErrorReason::PathExists,
                    format!("{} exists and is not a directory", path.display()),
                )
                .meta("path", path.display())
                .build())
            }
            Err(_) => {}
        }
        // On a blocking thread: the path can be on the Cua Volume.
        let made = path.clone();
        tokio::task::spawn_blocking(move || create_dir(&made, body.parents, body.mode))
            .await
            .map_err(|e| crate::error::internal(e.to_string()))?
            .map_err(|e| io_status(&e, &path))?;
        Ok(Response::new(MakeDirResponse {
            entry: Some(stat(&path, true, xattr::DEFAULT_NAMESPACE).await?),
            created: true,
        }))
    }

    async fn r#move(
        &self,
        request: Request<MoveRequest>,
    ) -> Result<Response<MoveResponse>, Status> {
        let viewer = crate::auth::caller(&request).viewer;
        let mut body = request.into_inner();
        let (acting, source) = self
            .acting_path(viewer.as_deref(), &body.run_as, &body.source)
            .await?;
        let (_, destination) = self
            .acting_path(viewer.as_deref(), &body.run_as, &body.destination)
            .await?;
        if let Acting::Other(_, mut client) = acting {
            body.source = source.display().to_string();
            body.destination = destination.display().to_string();
            body.run_as.clear();
            return client.r#move(body).await;
        }
        // One blocking step: a request that is dropped midway still finishes
        // or undoes its move.
        let (from, to) = (source, destination.clone());
        tokio::task::spawn_blocking(move || {
            relocate::move_entry(&from, &to, body.overwrite, body.create_parents)
        })
        .await
        .map_err(|e| crate::error::internal(e.to_string()))?
        .map_err(|e| match e {
            relocate::MoveError::Invalid(message) => crate::error::invalid(message),
            relocate::MoveError::Exists => StatusBuilder::new(
                Code::AlreadyExists,
                ErrorReason::PathExists,
                format!("{} already exists", destination.display()),
            )
            .meta("path", destination.display())
            .build(),
            relocate::MoveError::Io(e, path) => io_status(&e, &path),
        })?;
        Ok(Response::new(MoveResponse {
            entry: Some(stat(&destination, false, xattr::DEFAULT_NAMESPACE).await?),
        }))
    }

    async fn remove(
        &self,
        request: Request<RemoveRequest>,
    ) -> Result<Response<RemoveResponse>, Status> {
        let viewer = crate::auth::caller(&request).viewer;
        let mut body = request.into_inner();
        let (acting, path) = self
            .acting_path(viewer.as_deref(), &body.run_as, &body.path)
            .await?;
        if let Acting::Other(_, mut client) = acting {
            body.path = path.display().to_string();
            body.run_as.clear();
            return client.remove(body).await;
        }
        let meta = match tokio::fs::symlink_metadata(&path).await {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && body.missing_ok => {
                return Ok(Response::new(RemoveResponse {}))
            }
            Err(e) => return Err(io_status(&e, &path)),
        };
        let result = if meta.is_dir() {
            if body.recursive {
                tokio::fs::remove_dir_all(&path).await
            } else {
                tokio::fs::remove_dir(&path).await
            }
        } else {
            tokio::fs::remove_file(&path).await
        };
        result.map_err(|e| io_status(&e, &path))?;
        Ok(Response::new(RemoveResponse {}))
    }

    async fn watch_dir(
        &self,
        request: Request<WatchDirRequest>,
    ) -> Result<Response<Self::WatchDirStream>, Status> {
        let viewer = crate::auth::caller(&request).viewer;
        let mut body = request.into_inner();
        let (acting, path) = self
            .acting_path(viewer.as_deref(), &body.run_as, &body.path)
            .await?;
        if let Acting::Other(_, mut client) = acting {
            body.path = path.display().to_string();
            body.run_as.clear();
            let stream = client.watch_dir(body).await?.into_inner();
            return Ok(Response::new(relayed(client, stream)));
        }
        let namespace = xattr::namespace(&body.xattr_namespace)?;
        let meta = tokio::fs::metadata(&path)
            .await
            .map_err(|e| io_status(&e, &path))?;
        if !meta.is_dir() {
            return Err(status(
                Code::FailedPrecondition,
                ErrorReason::NotADirectory,
                format!("{}: not a directory", path.display()),
            ));
        }
        let keepalive = crate::util::keepalive(duration(body.keepalive_interval.as_ref()));
        // Watch events flow through a bounded queue; a full queue becomes an
        // overflow notice instead of blocking the notifier thread.
        let (events_tx, mut events_rx) = mpsc::channel::<watch::WatchMessage>(4096);
        let overflow = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sink: Arc<dyn Fn(watch::WatchMessage) + Send + Sync> = {
            let overflow = overflow.clone();
            let events_tx = events_tx.clone();
            Arc::new(move |message| {
                if events_tx.try_send(message).is_err() {
                    overflow.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            })
        };
        let force_poll = self.state.ctx.config().force_poll_watcher;
        let root = path.clone();
        let armed = arm_off_worker(&path, move || {
            watch::arm(&root, body.recursive, force_poll, &namespace, sink)
        })
        .await?;
        drop(events_tx);
        let (tx, rx) = mpsc::channel::<Result<WatchDirResponse, Status>>(64);
        tokio::spawn(async move {
            let _armed = armed;
            let wrap = |m| Ok(WatchDirResponse { message: Some(m) });
            if tx
                .send(wrap(WatchMessageProto::Started(WatchStarted {})))
                .await
                .is_err()
            {
                return;
            }
            let mut last = tokio::time::Instant::now();
            loop {
                let message = tokio::select! {
                    message = events_rx.recv() => match message {
                        Some(watch::WatchMessage::Event(e)) => WatchMessageProto::Event(e),
                        Some(watch::WatchMessage::Overflow) => WatchMessageProto::Overflow(WatchOverflow {}),
                        None => return,
                    },
                    _ = tokio::time::sleep_until(last + keepalive) => WatchMessageProto::Keepalive(KeepAlive {}),
                    _ = tx.closed() => return,
                };
                if overflow.swap(false, std::sync::atomic::Ordering::SeqCst)
                    && tx
                        .send(wrap(WatchMessageProto::Overflow(WatchOverflow {})))
                        .await
                        .is_err()
                {
                    return;
                }
                if tx.send(wrap(message)).await.is_err() {
                    return;
                }
                last = tokio::time::Instant::now();
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn create_watcher(
        &self,
        request: Request<CreateWatcherRequest>,
    ) -> Result<Response<CreateWatcherResponse>, Status> {
        let viewer = crate::auth::caller(&request).viewer;
        let mut body = request.into_inner();
        let (acting, path) = self
            .acting_path(viewer.as_deref(), &body.run_as, &body.path)
            .await?;
        if let Acting::Other(user, mut client) = acting {
            body.path = path.display().to_string();
            body.run_as.clear();
            let response = client.create_watcher(body).await?;
            self.state
                .runas
                .add_route(&response.get_ref().watcher_id, &user);
            return Ok(response);
        }
        let namespace = xattr::namespace(&body.xattr_namespace)?;
        let meta = tokio::fs::metadata(&path)
            .await
            .map_err(|e| io_status(&e, &path))?;
        if !meta.is_dir() {
            return Err(status(
                Code::FailedPrecondition,
                ErrorReason::NotADirectory,
                format!("{}: not a directory", path.display()),
            ));
        }
        let force_poll = self.state.ctx.config().force_poll_watcher;
        let root = path.clone();
        let watcher = arm_off_worker(&path, move || {
            watch::BufferedWatcher::new(&root, body.recursive, force_poll, &namespace)
        })
        .await?;
        let id = format!("w-{}", random_id(12));
        self.state
            .watchers
            .lock()
            .expect("watchers lock")
            .insert(id.clone(), Arc::new(watcher));
        Ok(Response::new(CreateWatcherResponse { watcher_id: id }))
    }

    async fn get_watcher_events(
        &self,
        request: Request<GetWatcherEventsRequest>,
    ) -> Result<Response<GetWatcherEventsResponse>, Status> {
        let body = request.into_inner();
        if let Some((_, mut client)) = self.state.runas.routed(&body.watcher_id).await? {
            let id = body.watcher_id.clone();
            let result = client.get_watcher_events(body).await;
            // The helper dropped an idle watcher: forget the route too.
            if matches!(&result, Err(e) if e.code() == Code::NotFound) {
                self.state.runas.remove_route(&id);
            }
            return result;
        }
        let watcher = self
            .state
            .watchers
            .lock()
            .expect("watchers lock")
            .get(&body.watcher_id)
            .cloned()
            .ok_or_else(|| session_not_found("watcher", &body.watcher_id))?;
        let (events, overflowed) = watcher.drain(body.max_events as usize);
        Ok(Response::new(GetWatcherEventsResponse {
            events,
            overflowed,
        }))
    }

    async fn remove_watcher(
        &self,
        request: Request<RemoveWatcherRequest>,
    ) -> Result<Response<RemoveWatcherResponse>, Status> {
        let body = request.into_inner();
        if let Some((_, mut client)) = self.state.runas.routed(&body.watcher_id).await? {
            let id = body.watcher_id.clone();
            let result = client.remove_watcher(body).await;
            self.state.runas.remove_route(&id);
            return result;
        }
        self.state
            .watchers
            .lock()
            .expect("watchers lock")
            .remove(&body.watcher_id)
            .ok_or_else(|| session_not_found("watcher", &body.watcher_id))?;
        Ok(Response::new(RemoveWatcherResponse {}))
    }

    async fn read_file(
        &self,
        request: Request<ReadFileRequest>,
    ) -> Result<Response<Self::ReadFileStream>, Status> {
        let viewer = crate::auth::caller(&request).viewer;
        let mut body = request.into_inner();
        let (acting, path) = self
            .acting_path(viewer.as_deref(), &body.run_as, &body.path)
            .await?;
        if let Acting::Other(_, mut client) = acting {
            body.path = path.display().to_string();
            body.run_as.clear();
            let stream = client.read_file(body).await?.into_inner();
            return Ok(Response::new(relayed(client, stream)));
        }
        let namespace = xattr::namespace(&body.xattr_namespace)?;
        let meta = tokio::fs::metadata(&path)
            .await
            .map_err(|e| io_status(&e, &path))?;
        if meta.is_dir() {
            return Err(status(
                Code::FailedPrecondition,
                ErrorReason::IsADirectory,
                format!("{}: is a directory", path.display()),
            ));
        }
        if body.bulk_slot != 0 {
            return self.read_file_bulk(&path, &meta, &body).await;
        }
        let mut file = offworker::OffWorker::new(paths::open_for_read_async(&path).await?);
        if body.offset > 0 {
            file.seek(std::io::SeekFrom::Start(body.offset))
                .await
                .map_err(|e| io_status(&e, &path))?;
        }
        let chunk_size = match body.chunk_size {
            0 => PREFERRED_CHUNK_BYTES,
            n => n.min(MAX_CHUNK_BYTES),
        } as usize;
        let limit = if body.length == 0 {
            u64::MAX
        } else {
            body.length
        };
        let entry = {
            let (path, meta) = (path.clone(), meta.clone());
            tokio::task::spawn_blocking(move || {
                entry_info_with_metadata(&path, &meta, &namespace, true)
            })
            .await
            .map_err(|e| crate::error::internal(e.to_string()))?
        };
        let file_len = meta.len();
        let (tx, rx) = mpsc::channel::<Result<ReadFileResponse, Status>>(4);
        tokio::spawn(async move {
            let wrap = |m| Ok(ReadFileResponse { message: Some(m) });
            if tx.send(wrap(ReadMessage::Entry(entry))).await.is_err() {
                return;
            }
            let mut hasher = body.compute_sha256.then(Sha256::new);
            let mut offset = body.offset;
            let mut sent = 0u64;
            // The file's size when opened: a small file gets a small buffer
            // even with large chunks (a file that grows is still read on).
            let mut expected = file_len.saturating_sub(body.offset);
            while sent < limit {
                let want = (limit - sent)
                    .min(chunk_size as u64)
                    .min(expected.max(64 * 1024)) as usize;
                expected = expected.saturating_sub(want as u64);
                let mut buf = vec![0u8; want];
                let mut filled = 0;
                while filled < want {
                    match file.read(&mut buf[filled..]).await {
                        Ok(0) => break,
                        Ok(n) => filled += n,
                        Err(e) => {
                            let _ = tx.send(Err(io_status(&e, &path))).await;
                            return;
                        }
                    }
                }
                if filled == 0 {
                    break;
                }
                buf.truncate(filled);
                if let Some(h) = hasher.as_mut() {
                    h.update(&buf);
                }
                let chunk = FileChunk { offset, data: buf };
                offset += filled as u64;
                sent += filled as u64;
                if tx.send(wrap(ReadMessage::Chunk(chunk))).await.is_err() {
                    return;
                }
                if filled < want {
                    break;
                }
            }
            let _ = tx
                .send(wrap(ReadMessage::End(ReadFileEnd {
                    bytes_read: sent,
                    sha256: hasher.map(|h| hex_digest(h.finalize())).unwrap_or_default(),
                })))
                .await;
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn write_file(
        &self,
        request: Request<Streaming<WriteFileRequest>>,
    ) -> Result<Response<WriteFileResponse>, Status> {
        let viewer = crate::auth::caller(&request).viewer;
        let mut stream = request.into_inner();
        let first = stream
            .message()
            .await?
            .ok_or_else(|| crate::error::invalid("empty WriteFile stream"))?;
        let Some(WriteMessage::Header(header)) = first.message else {
            return Err(crate::error::invalid(
                "the first WriteFile message must be a header",
            ));
        };
        let (acting, path) = self
            .acting_path(viewer.as_deref(), &header.run_as, &header.path)
            .await?;
        if let Acting::Other(_, client) = acting {
            let mut header = header;
            header.path = path.display().to_string();
            header.run_as.clear();
            let mut write = RelayedWrite::start(client, header).await?;
            loop {
                let message = tokio::select! {
                    message = stream.message() => message?,
                    status = write.ended() => return Err(status),
                };
                match message {
                    Some(message) => write.send(message).await?,
                    None => return write.finish().await,
                }
            }
        }
        let mut writer = AtomicWriter::create(target_for(path, &header)?).await?;
        loop {
            let message = match stream.message().await {
                Ok(Some(message)) => message,
                Ok(None) => break,
                Err(status) => {
                    writer.abort().await;
                    return Err(status);
                }
            };
            match message.message {
                Some(WriteMessage::Data(data)) => {
                    if let Some(error) = chunk_too_large(data.len(), MAX_CHUNK_BYTES) {
                        writer.abort().await;
                        return Err(error);
                    }
                    if let Err(error) = writer.write(&data).await {
                        writer.abort().await;
                        return Err(error);
                    }
                }
                Some(WriteMessage::Header(_)) => {
                    writer.abort().await;
                    return Err(crate::error::invalid("header may only be sent once"));
                }
                None => {}
            }
        }
        let (entry, sha256) = writer
            .finish(header.expected_size, &header.expected_sha256)
            .await?;
        Ok(Response::new(WriteFileResponse {
            entry: Some(entry),
            sha256,
        }))
    }

    async fn begin_upload(
        &self,
        request: Request<BeginUploadRequest>,
    ) -> Result<Response<BeginUploadResponse>, Status> {
        let viewer = crate::auth::caller(&request).viewer;
        let mut body = request.into_inner();
        let header = body
            .header
            .take()
            .ok_or_else(|| crate::error::invalid("header is required"))?;
        let (acting, path) = self
            .acting_path(viewer.as_deref(), &header.run_as, &header.path)
            .await?;
        if let Acting::Other(user, mut client) = acting {
            let mut header = header;
            header.path = path.display().to_string();
            header.run_as.clear();
            body.header = Some(header);
            let response = client.begin_upload(body).await?;
            self.state
                .runas
                .add_route(&response.get_ref().upload_id, &user);
            return Ok(response);
        }
        let ttl = duration(body.ttl.as_ref())
            .filter(|d| !d.is_zero())
            .unwrap_or(UPLOAD_DEFAULT_TTL)
            .min(UPLOAD_MAX_TTL);
        if !body.upload_id.is_empty() {
            let existing = self
                .state
                .uploads
                .lock()
                .expect("uploads lock")
                .get(&body.upload_id)
                .cloned();
            if let Some(existing) = existing {
                return resume_upload(&existing, body.upload_id, &path).await;
            }
        }
        let id = if body.upload_id.is_empty() {
            format!("u-{}", random_id(16))
        } else {
            body.upload_id
        };
        let writer = AtomicWriter::create(target_for(path.clone(), &header)?).await?;
        let upload = Upload {
            path: path.clone(),
            header,
            writer: Some(writer),
            ttl,
            expires: Instant::now() + ttl,
        };
        let raced = {
            use std::collections::hash_map::Entry;
            let mut uploads = self.state.uploads.lock().expect("uploads lock");
            match uploads.entry(id.clone()) {
                Entry::Occupied(entry) => Some((entry.get().clone(), upload)),
                Entry::Vacant(entry) => {
                    entry.insert(Arc::new(tokio::sync::Mutex::new(upload)));
                    None
                }
            }
        };
        // Another request began the same upload meanwhile, and may have sent
        // some of it already: that one goes on.
        if let Some((existing, unused)) = raced {
            if let Some(writer) = unused.writer {
                writer.abort().await;
            }
            return resume_upload(&existing, id, &path).await;
        }
        Ok(Response::new(BeginUploadResponse {
            upload_id: id,
            received_bytes: 0,
            max_chunk_bytes: MAX_CHUNK_BYTES,
            expires_at: Some(timestamp(SystemTime::now() + ttl)),
        }))
    }

    async fn upload_chunk(
        &self,
        request: Request<UploadChunkRequest>,
    ) -> Result<Response<UploadChunkResponse>, Status> {
        let mut body = request.into_inner();
        if let Some(error) = chunk_too_large(body.data.len(), MAX_CHUNK_BYTES) {
            return Err(error);
        }
        if let Some((_, mut client)) = self.state.runas.routed(&body.upload_id).await? {
            return client.upload_chunk(body).await;
        }
        // The bytes may sit in a bulk slot instead of the message.
        let slot = if body.bulk_slot != 0 {
            if !body.data.is_empty() {
                return Err(crate::error::invalid("bulk_slot with data"));
            }
            Some(bulk_fetch(body.bulk_slot, body.bulk_len).await?)
        } else {
            None
        };
        let len = slot.as_ref().map_or(body.data.len(), |b| b.0 as usize);
        let upload = self.state.upload(&body.upload_id)?;
        let mut upload = upload.lock().await;
        let ttl = upload.ttl;
        let writer = upload
            .writer
            .as_mut()
            .ok_or_else(|| session_not_found("upload", &body.upload_id))?;
        let received = writer.written();
        // None: past any offset, so neither the next chunk nor a repeated one.
        let end = body.offset.checked_add(len as u64);
        let duplicate = if body.offset == received {
            match &slot {
                Some((n, buf)) => writer.write(&buf.as_slice()[..*n as usize]).await?,
                None => writer.write(&std::mem::take(&mut body.data)).await?,
            }
            false
        } else if end.is_some_and(|end| end <= received) {
            true
        } else {
            return Err(StatusBuilder::new(
                Code::FailedPrecondition,
                ErrorReason::OffsetMismatch,
                format!("expected offset {received}, got {}", body.offset),
            )
            .meta("expected_offset", received)
            .build());
        };
        let received = writer.written();
        upload.expires = Instant::now() + ttl;
        Ok(Response::new(UploadChunkResponse {
            received_bytes: received,
            duplicate,
            expires_at: Some(timestamp(SystemTime::now() + ttl)),
        }))
    }

    async fn commit_upload(
        &self,
        request: Request<CommitUploadRequest>,
    ) -> Result<Response<CommitUploadResponse>, Status> {
        let body = request.into_inner();
        if let Some((_, mut client)) = self.state.runas.routed(&body.upload_id).await? {
            let id = body.upload_id.clone();
            let result = client.commit_upload(body).await;
            // A failed commit leaves no session behind in the helper either.
            self.state.runas.remove_route(&id);
            return result;
        }
        let upload = self.state.upload(&body.upload_id)?;
        let mut upload = upload.lock().await;
        let writer = upload
            .writer
            .take()
            .ok_or_else(|| session_not_found("upload", &body.upload_id))?;
        self.state
            .uploads
            .lock()
            .expect("uploads lock")
            .remove(&body.upload_id);
        let expected_sha = if body.sha256.is_empty() {
            upload.header.expected_sha256.clone()
        } else {
            body.sha256
        };
        let (entry, sha256) = writer
            .finish(upload.header.expected_size, &expected_sha)
            .await?;
        Ok(Response::new(CommitUploadResponse {
            entry: Some(entry),
            sha256,
        }))
    }

    async fn abort_upload(
        &self,
        request: Request<AbortUploadRequest>,
    ) -> Result<Response<AbortUploadResponse>, Status> {
        let body = request.into_inner();
        if let Some((_, mut client)) = self.state.runas.routed(&body.upload_id).await? {
            let id = body.upload_id.clone();
            let result = client.abort_upload(body).await;
            self.state.runas.remove_route(&id);
            return result;
        }
        let upload = self.state.upload(&body.upload_id)?;
        self.state
            .uploads
            .lock()
            .expect("uploads lock")
            .remove(&body.upload_id);
        if let Some(writer) = upload.lock().await.writer.take() {
            writer.abort().await;
        }
        Ok(Response::new(AbortUploadResponse {}))
    }

    async fn create_signed_url(
        &self,
        request: Request<CreateSignedUrlRequest>,
    ) -> Result<Response<CreateSignedUrlResponse>, Status> {
        let caller = crate::auth::caller(&request);
        // A URL signed for an account is bound to it, so it ends with the
        // account's access. Only the root token signs one bound to no one.
        if caller.viewer.is_some() || (caller.asserted && caller.account.is_none()) {
            return Err(StatusBuilder::new(
                Code::PermissionDenied,
                ErrorReason::PermissionDenied,
                "only the Space's owner or an account that may edit it can sign file URLs",
            )
            .build());
        }
        let body = request.into_inner();
        // The user must exist and be reachable now: a URL for a user the
        // agent cannot act as would only fail later, at the holder.
        let path = if body.run_as.is_empty() {
            self.resolve(&body.path)?
        } else {
            let user = self.state.runas.check(&body.run_as)?;
            self.state.resolver.resolve_for(&user, &body.path)?
        };
        let method = match SignedUrlMethod::try_from(body.method) {
            Ok(SignedUrlMethod::Get) => "GET",
            Ok(SignedUrlMethod::Put) => "PUT",
            _ => return Err(crate::error::invalid("method must be GET or PUT")),
        };
        let ttl = duration(body.ttl.as_ref())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| crate::error::invalid("ttl is required"))?;
        if ttl > crate::http::files::MAX_SIGNED_URL_TTL {
            return Err(crate::error::invalid("ttl may be at most 24 hours"));
        }
        let signed = crate::http::files::sign(
            &self.state.ctx,
            method,
            &path.display().to_string(),
            SystemTime::now() + ttl,
            crate::http::files::Extras {
                content_type: body.content_type,
                download_name: body.download_name,
                run_as: body.run_as,
                create_parents: body.create_parents,
            },
            caller.account.as_ref(),
        )
        .map_err(crate::error::invalid)?;
        Ok(Response::new(CreateSignedUrlResponse {
            url_path: signed.url_path,
            expires_at: Some(timestamp(signed.expires_at)),
        }))
    }
}

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
mod remote_mode_tests {
    use super::remote_mode;

    #[test]
    fn remote_writes_keep_only_rwx_bits() {
        assert_eq!(remote_mode(0o4755), 0o755);
        assert_eq!(remote_mode(0o2750), 0o750);
        assert_eq!(remote_mode(0o1777), 0o777);
        assert_eq!(remote_mode(0o644), 0o644);
    }
}
