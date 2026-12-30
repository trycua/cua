// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `TeleportService`: chunked app-session import and file transfers into
//! the guest's Downloads folder. Replaces the old `:8700` teleport server.

use std::collections::HashMap;
use std::io::{Read as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cua_proto::env::v1::teleport_service_server::{TeleportService, TeleportServiceServer};
use cua_proto::env::v1::*;
use cua_spacesd_teleport::bundle::DEFAULT_MAX_TOTAL_BYTES;
use cua_spacesd_teleport::ledger::{
    create_new_private, create_private_dir_all, now_ms, LEGACY_ROOT,
};
use cua_spacesd_teleport::{
    conflict_free_path, validate_relative_path, Delivery, IgnoreRules, LedgerStore, Receiver,
};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tonic::{Code, Request, Response, Status};

use crate::config::MAX_CHUNK_BYTES;
use crate::context::ServerContext;
use crate::error::{io_status, session_not_found, status, StatusBuilder};
use crate::filesystem::rename_new;
use crate::util::{duration, hex_digest, system_time};

/// Default lifetime of a partial import or transfer.
pub const DEFAULT_TTL: Duration = Duration::from_secs(60 * 60);

/// Feature advertised when `WipeImport`, import ledgers and
/// `ImportOptions.expires_at_ms` are supported. Not an app id: consumers
/// that list `teleport.<app>` features must skip it.
pub const WIPE_FEATURE: &str = "teleport.wipe";

/// How often partial uploads and expired ledgers are swept.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// Most bytes one import may upload: the largest bundle the importer takes,
/// plus room for its manifest and tar framing.
pub const MAX_UPLOAD_BYTES: u64 = DEFAULT_MAX_TOTAL_BYTES + 128 * 1024 * 1024;

/// Most imports that may be staged at once. An abandoned one counts until it
/// expires ([`DEFAULT_TTL`]).
pub const MAX_ACTIVE_UPLOADS: usize = 4;

/// Most bytes of a sealed delivery, which has to be opened in memory: the
/// largest plaintext, plus room for the envelope's own fields.
const MAX_SEALED_BYTES: u64 = cua_machine_seal::MAX_PLAINTEXT_LEN as u64 + 1024 * 1024;

/// Extension of a staged upload in the staging directory.
const STAGING_EXTENSION: &str = "bundle";

/// Extension of the notes in the staging directory that say where a transfer
/// keeps its files until the commit ([`note_transfer`]).
const TRANSFER_EXTENSION: &str = "transfer";

/// Starts the name of a transfer's staging directory; a random id follows.
const TRANSFER_PREFIX: &str = ".cua-transfer-";

/// A staged upload on disk. It holds plaintext credentials, so it is deleted
/// on drop, however the import ends.
struct StagingFile(PathBuf);

impl Drop for StagingFile {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_file(&self.0) {
            tracing::warn!(path = %self.0.display(), error = %e, "staged teleport upload not removed");
        }
    }
}

/// What an import holds while its upload is in progress. Dropped in this
/// order: the file is closed and deleted before its slot is free again.
struct Staged {
    file: tokio::fs::File,
    path: StagingFile,
    /// The import's place among [`MAX_ACTIVE_UPLOADS`].
    _slot: OwnedSemaphorePermit,
}

struct Import {
    app: String,
    received: u64,
    hasher: Sha256,
    expires: Instant,
    /// `None` once the import ended and left `imports`: a request that was
    /// waiting for it must not write to it any more. That request (or the
    /// sweep) still has a reference to the import, so the file and the slot
    /// cannot wait for the last one to go.
    staged: Option<Staged>,
}

impl Import {
    fn file(&mut self) -> std::io::Result<&mut tokio::fs::File> {
        match &mut self.staged {
            Some(staged) => Ok(&mut staged.file),
            None => Err(std::io::Error::other("the import has ended")),
        }
    }

    /// Writes `data` at the end of what was received. Seeks first: a request
    /// cancelled halfway may have left part of its chunk behind.
    async fn append(&mut self, data: &[u8]) -> std::io::Result<()> {
        let received = self.received;
        let file = self.file()?;
        file.seek(SeekFrom::Start(received)).await?;
        file.write_all(data).await?;
        file.flush().await?;
        self.hasher.update(data);
        self.received += data.len() as u64;
        Ok(())
    }

    /// Cuts the staged file back to what was received and hashed: a cancelled
    /// request may have left more.
    async fn trim(&mut self) -> std::io::Result<()> {
        let received = self.received;
        self.file()?.set_len(received).await
    }
}

struct Transfer {
    root: PathBuf,
    staging: PathBuf,
    /// Says where `staging` is, for a spacesd that starts after this one ended.
    note: PathBuf,
    accepted: Vec<TransferEntry>,
    ignored: Vec<String>,
    received: Vec<u64>,
    hashers: Vec<Sha256>,
    conflict: ConflictPolicy,
    honor_gitignore: bool,
    ttl: Duration,
    expires: Instant,
    /// The entries dealt with so far, by index. A commit that failed or was
    /// cut off goes on from there: what it moved is no longer staged.
    outcomes: Vec<Option<Outcome>>,
    /// What `honor_gitignore` leaves out, read once: the files that say so
    /// are moved too.
    rules: Option<IgnoreRules>,
    /// Set as the transfer leaves `transfers`, by whoever holds its lock: a
    /// request that was waiting for it must not touch its staging directory
    /// any more. One that is not closed is in the map, under its own id.
    closed: bool,
}

/// What a commit did with one entry.
#[derive(Clone)]
enum Outcome {
    Published(ReceivedFile),
    Skipped,
    Directory,
}

impl Transfer {
    /// Where the content of entry `index` is kept until the commit. Named by
    /// index: two entries whose names differ only in case are one file where
    /// the file system ignores case.
    fn staged_path(&self, index: usize) -> PathBuf {
        self.staging.join(index.to_string())
    }

    /// Deletes what is staged. A directory that could not be deleted keeps its
    /// note, so the next start tries again.
    async fn discard(&self) {
        match tokio::fs::remove_dir_all(&self.staging).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                tracing::warn!(path = %self.staging.display(), error = %e, "transfer staging not removed");
            }
            _ => {
                let _ = tokio::fs::remove_file(&self.note).await;
            }
        }
    }

    /// Moves every entry that is not yet dealt with to its place. Blocking.
    fn publish(&mut self) -> Result<(), Status> {
        if self.honor_gitignore && self.rules.is_none() {
            let mut rules = IgnoreRules::default();
            for (index, file) in self.accepted.iter().enumerate() {
                let rel = Path::new(&file.relative_path);
                if rel.file_name().is_some_and(|n| n == ".gitignore") && !file.directory {
                    let staged = self.staged_path(index);
                    let contents = match std::fs::read(&staged) {
                        // An empty file has no chunks to stage.
                        Err(e) if file.size == 0 && e.kind() == std::io::ErrorKind::NotFound => {
                            Vec::new()
                        }
                        read => read.map_err(|e| io_status(&e, &staged))?,
                    };
                    rules
                        .add_gitignore(rel.parent().unwrap_or(Path::new("")), &contents)
                        .map_err(crate::error::invalid)?;
                }
            }
            self.rules = Some(rules);
        }
        for index in 0..self.accepted.len() {
            if self.outcomes[index].is_none() {
                self.outcomes[index] = Some(self.publish_entry(index)?);
            }
        }
        Ok(())
    }

    fn publish_entry(&self, index: usize) -> Result<Outcome, Status> {
        let file = &self.accepted[index];
        let rel = Path::new(&file.relative_path);
        let ignored = |rules: &IgnoreRules| rules.is_ignored(rel, file.directory);
        if self.rules.as_ref().is_some_and(ignored) {
            return Ok(Outcome::Skipped);
        }
        let target = self.root.join(rel);
        if file.directory {
            std::fs::create_dir_all(&target).map_err(|e| io_status(&e, &target))?;
            return Ok(Outcome::Directory);
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| io_status(&e, parent))?;
        }
        let staged = self.staged_path(index);
        if file.size == 0 && !staged.exists() {
            std::fs::write(&staged, b"").map_err(|e| io_status(&e, &staged))?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = if file.mode == 0 {
                0o644
            } else {
                crate::filesystem::remote_mode(file.mode)
            };
            // Before the rename: it may be a private file.
            let _ = std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(mode));
        }
        // Unless told to overwrite, the rename itself refuses a taken name:
        // another transfer may take it after any check made before.
        let final_path = loop {
            let (path, moved) = match self.conflict {
                ConflictPolicy::Overwrite => {
                    let moved = std::fs::rename(&staged, &target);
                    (target.clone(), moved)
                }
                ConflictPolicy::Skip => (target.clone(), rename_new(&staged, &target)),
                _ => {
                    let free = conflict_free_path(&target);
                    let moved = rename_new(&staged, &free);
                    (free, moved)
                }
            };
            match moved {
                Ok(()) => break path,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => match self.conflict {
                    ConflictPolicy::Skip => return Ok(Outcome::Skipped),
                    ConflictPolicy::Overwrite => return Err(io_status(&e, &path)),
                    _ => continue,
                },
                Err(e) => return Err(io_status(&e, &path)),
            }
        };
        if let Some(mtime) = &file.modified_at {
            if let Ok(handle) = std::fs::File::options().write(true).open(&final_path) {
                let _ = handle.set_modified(system_time(mtime));
            }
        }
        Ok(Outcome::Published(ReceivedFile {
            path: final_path.display().to_string(),
            size: file.size,
            sha256: file.sha256.to_ascii_lowercase(),
        }))
    }

    /// Stores one chunk at the end of what entry `index` has. Blocking.
    ///
    /// The staged file is cut back to the received length first: a write that
    /// failed halfway leaves part of its chunk, and appending the retried
    /// chunk after it would publish a corrupt file under the right digest.
    fn append(&mut self, index: usize, data: &[u8]) -> Result<(), Status> {
        use std::io::{Seek as _, Write as _};
        let path = self.staged_path(index);
        let received = self.received[index];
        let written = (|| {
            let mut out = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(&path)?;
            if out.metadata()?.len() < received {
                return Err(std::io::Error::other("the staged file lost data"));
            }
            out.set_len(received)?;
            out.seek(SeekFrom::Start(received))?;
            out.write_all(data)
        })();
        written.map_err(|e| io_status(&e, &path))?;
        self.hashers[index].update(data);
        self.received[index] = received + data.len() as u64;
        Ok(())
    }
}

/// The gRPC service.
#[derive(Clone)]
pub struct TeleportServiceImpl {
    ctx: ServerContext,
    receiver: Arc<Receiver>,
    ledger: LedgerStore,
    imports: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<Import>>>>>,
    transfers: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<Transfer>>>>>,
    /// One permit per upload that may be staged.
    upload_slots: Arc<Semaphore>,
    /// Bundles are held in memory while they are imported, so one at a time.
    import_turn: Arc<Semaphore>,
    max_upload_bytes: u64,
}

impl TeleportServiceImpl {
    /// Creates the service. `receiver` decides where imports land and how
    /// apps are launched (tests pass a fake host).
    pub fn new(ctx: ServerContext, receiver: Arc<Receiver>) -> Self {
        let ledger = match &ctx.config().teleport_ledger_dir {
            Some(dir) => LedgerStore::new(dir),
            None => {
                let store = LedgerStore::new(LedgerStore::default_root(&ctx.config().data_dir));
                if let Err(e) = store.adopt(Path::new(LEGACY_ROOT)) {
                    tracing::warn!(error = %e, "older teleport ledgers left in {LEGACY_ROOT}");
                }
                store
            }
        };
        let service = Self {
            ctx,
            receiver,
            ledger,
            imports: Arc::default(),
            transfers: Arc::default(),
            upload_slots: Arc::new(Semaphore::new(MAX_ACTIVE_UPLOADS)),
            import_turn: Arc::new(Semaphore::new(1)),
            max_upload_bytes: MAX_UPLOAD_BYTES,
        };
        // Before the first upload can be staged: whatever is there now
        // belongs to a process that is gone.
        remove_stale_staging(&service.staging_dir());
        let sweeper = service.clone();
        let shutdown = service.ctx.shutdown_token();
        tokio::spawn(async move {
            // The first tick completes immediately: that is the startup
            // sweep, which wipes imports that expired while spacesd (or the
            // guest) was down.
            let mut tick = tokio::time::interval(SWEEP_INTERVAL);
            loop {
                tokio::select! {
                    _ = tick.tick() => sweeper.sweep().await,
                    _ = shutdown.cancelled() => return,
                }
            }
        });
        service
    }

    /// Tonic server.
    pub fn into_server(self) -> TeleportServiceServer<Self> {
        TeleportServiceServer::new(self)
            .max_decoding_message_size(crate::config::MAX_MESSAGE_BYTES as usize)
    }

    /// App ids this guest can import.
    pub fn supported_apps(&self) -> Vec<String> {
        self.receiver.provider_ids()
    }

    /// Where import ledgers live.
    pub fn ledger_store(&self) -> &LedgerStore {
        &self.ledger
    }

    /// Wipes every ledgered import whose `expires_at_ms` is at or before
    /// `now_ms`. An unreadable ledger is logged and left for the next sweep.
    /// Returns the wiped import ids.
    pub async fn sweep_ledgers(&self, now_ms: u64) -> Vec<String> {
        let store = self.ledger.clone();
        let receiver = self.receiver.clone();
        let swept = tokio::task::spawn_blocking(move || {
            store.sweep_expired(now_ms, &receiver.dest_home, &*receiver.host)
        })
        .await;
        let Ok((wiped, unreadable)) = swept else {
            tracing::warn!("teleport ledger sweep panicked");
            return Vec::new();
        };
        for bad in &unreadable {
            tracing::warn!(
                path = %bad.path.display(),
                error = %bad.error,
                "unreadable teleport ledger left for the next sweep"
            );
        }
        for w in &wiped {
            log_wipe(&w.import_id, &w.report, "expired");
        }
        wiped.into_iter().map(|w| w.import_id).collect()
    }

    async fn sweep(&self) {
        self.sweep_ledgers(now_ms()).await;
        let now = Instant::now();
        let expired: Vec<_> = {
            let imports = self.imports.lock().expect("imports");
            imports.keys().cloned().collect()
        };
        for id in expired {
            let entry = self.imports.lock().expect("imports").get(&id).cloned();
            if let Some(entry) = entry {
                let mut import = entry.lock().await;
                if import.staged.is_some() && import.expires <= now {
                    self.finish_import(&id, &mut import);
                }
            }
        }
        let ids: Vec<_> = self
            .transfers
            .lock()
            .expect("transfers")
            .keys()
            .cloned()
            .collect();
        for id in ids {
            let entry = self.transfers.lock().expect("transfers").get(&id).cloned();
            if let Some(entry) = entry {
                let mut transfer = entry.lock().await;
                if !transfer.closed && transfer.expires <= now {
                    self.close_transfer(&id, &mut transfer);
                    transfer.discard().await;
                }
            }
        }
    }

    /// Ends `transfer`, whose lock the caller holds: its id is free again.
    fn close_transfer(&self, id: &str, transfer: &mut Transfer) {
        transfer.closed = true;
        self.transfers.lock().expect("transfers").remove(id);
    }

    /// How far transfer `id` is, if it was begun and has not ended.
    async fn transfer_progress(&self, id: &str) -> Option<BeginReceiveFilesResponse> {
        loop {
            let entry = self.transfers.lock().expect("transfers").get(id).cloned()?;
            let transfer = entry.lock().await;
            if !transfer.closed {
                return Some(progress(id, &transfer));
            }
            // It ended meanwhile, and another may have taken its id.
        }
    }

    fn downloads(&self) -> PathBuf {
        if let Some(dir) = &self.ctx.config().downloads_dir {
            return dir.clone();
        }
        crate::filesystem::PathResolver::new(self.ctx.clone())
            .home()
            .join("Downloads")
    }

    fn staging_dir(&self) -> PathBuf {
        self.ctx.config().data_dir.join("teleport")
    }

    /// Forgets an import, and deletes its staged file and frees its upload
    /// slot now, whoever still refers to it.
    fn finish_import(&self, id: &str, import: &mut Import) {
        self.imports.lock().expect("imports").remove(id);
        import.staged = None;
    }
}

/// Writes `note`, which names the directory `staging` that is about to be
/// created. That one is in the folder the transfer goes to, which can be any
/// folder below Downloads, so nothing else tells a later spacesd where to look.
/// Blocking.
fn note_transfer(note: &Path, staging: &Path) -> std::io::Result<()> {
    use std::io::Write as _;
    if let Some(dir) = note.parent() {
        create_private_dir_all(dir)?;
    }
    create_new_private(note)?.write_all(staging.as_os_str().as_encoded_bytes())
}

/// Deletes the staging directory that `note` names, then `note` itself. Only a
/// directory with the note's own random id is deleted.
fn remove_noted_transfer(note: &Path) -> std::io::Result<()> {
    let bytes = std::fs::read(note)?;
    #[cfg(unix)]
    let staging = {
        use std::os::unix::ffi::OsStringExt as _;
        PathBuf::from(std::ffi::OsString::from_vec(bytes))
    };
    #[cfg(not(unix))]
    let staging = PathBuf::from(String::from_utf8_lossy(&bytes).into_owned());
    let id = note.file_stem().and_then(|id| id.to_str());
    let name = id.map(|id| format!("{TRANSFER_PREFIX}{id}"));
    let named = staging.file_name().and_then(|n| n.to_str());
    // A note that was cut off names nothing: its directory was not made yet.
    if staging.is_absolute() && name.is_some() && named == name.as_deref() {
        match std::fs::remove_dir_all(&staging) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    std::fs::remove_file(note)
}

/// Deletes the uploads and transfers a crash or restart left behind. The
/// ledgers in the staging directory stay.
fn remove_stale_staging(dir: &Path) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            tracing::warn!(path = %dir.display(), error = %e, "teleport staging not swept");
            return;
        }
    };
    let mut removed = 0;
    for entry in entries {
        let result = entry.and_then(|entry| {
            let path = entry.path();
            let is = |extension| path.extension().is_some_and(|e| e == extension);
            if is(STAGING_EXTENSION) && !entry.file_type()?.is_dir() {
                std::fs::remove_file(&path)?;
                removed += 1;
            } else if is(TRANSFER_EXTENSION) && entry.file_type()?.is_file() {
                remove_noted_transfer(&path)?;
                removed += 1;
            }
            Ok(())
        });
        if let Err(e) = result {
            tracing::warn!(path = %dir.display(), error = %e, "stale teleport upload not removed");
        }
    }
    if removed > 0 {
        tracing::info!(removed, "stale teleport uploads removed");
    }
}

/// The staged upload if it is a sealed delivery, or `None` for a plain
/// bundle, of which only the first bytes are read.
fn read_sealed(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    let mut file = std::fs::File::open(path)?;
    let mut raw = Vec::new();
    (&mut file)
        .take(cua_machine_seal::MAGIC.len() as u64)
        .read_to_end(&mut raw)?;
    if !cua_machine_seal::looks_sealed(&raw) {
        return Ok(None);
    }
    let size = file.metadata()?.len();
    if size > MAX_SEALED_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("sealed delivery: {size} bytes, at most {MAX_SEALED_BYTES} are allowed"),
        ));
    }
    file.take(MAX_SEALED_BYTES).read_to_end(&mut raw)?;
    Ok(Some(raw))
}

fn log_wipe(import_id: &str, report: &cua_spacesd_teleport::WipeReport, why: &str) {
    tracing::info!(
        import_id,
        why,
        removed = report.removed_paths.len(),
        restored = report.restored_paths.len(),
        keychain_items = report.keychain_items_removed,
        cookie_rows = report.cookie_rows_removed,
        "teleport import wiped"
    );
    for (path, reason) in &report.refused {
        tracing::warn!(import_id, path = %path.display(), reason, "ledgered path refused");
    }
    for error in &report.errors {
        tracing::warn!(import_id, error, "ledgered entry kept for retry");
    }
}

/// `create_new` (O_EXCL), mode 0600: a pre-planted file or symlink at the
/// staging path is refused instead of written through.
async fn create_staging_file(path: &Path) -> std::io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path).await
}

fn app_on_path(app: &str) -> bool {
    let candidates: &[&str] = match app {
        // The Spaces Linux image ships Chromium, which the Chrome importer
        // lands in and launches when there is no Google Chrome.
        "chrome" => &[
            "google-chrome",
            "google-chrome-stable",
            "chrome",
            "chromium",
            "chromium-browser",
        ],
        "chromium" => &["chromium", "chromium-browser"],
        "firefox" => &["firefox", "firefox-esr"],
        "vscode" => &["code"],
        other => return which(other),
    };
    candidates.iter().any(|c| which(c))
}

fn which(binary: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(binary).is_file()))
        .unwrap_or(false)
}

fn chunk_check(len: usize) -> Result<(), Status> {
    if len > MAX_CHUNK_BYTES as usize {
        return Err(StatusBuilder::new(
            Code::InvalidArgument,
            ErrorReason::LimitExceeded,
            format!("chunk of {len} bytes exceeds {MAX_CHUNK_BYTES}"),
        )
        .build());
    }
    Ok(())
}

fn offset_mismatch(expected: u64, got: u64) -> Status {
    StatusBuilder::new(
        Code::FailedPrecondition,
        ErrorReason::OffsetMismatch,
        format!("expected offset {expected}, got {got}"),
    )
    .meta("expected_offset", expected)
    .build()
}

#[tonic::async_trait]
impl TeleportService for TeleportServiceImpl {
    async fn get_manifest(
        &self,
        request: Request<GetManifestRequest>,
    ) -> Result<Response<GetManifestResponse>, Status> {
        let body = request.into_inner();
        let apps = self.supported_apps();
        let supported = apps.iter().any(|a| a.eq_ignore_ascii_case(&body.app));
        Ok(Response::new(GetManifestResponse {
            supported,
            limitation: if supported {
                String::new()
            } else {
                format!("no teleport provider for {:?} on this guest", body.app)
            },
            app_installed: supported && app_on_path(&body.app),
            app_running: false,
            bundle_version: cua_spacesd_teleport::BUNDLE_VERSION,
            scopes: if supported {
                vec![TeleportScope::Session as i32, TeleportScope::Profile as i32]
            } else {
                vec![]
            },
            supported_apps: apps,
        }))
    }

    async fn import_session(
        &self,
        request: Request<ImportSessionRequest>,
    ) -> Result<Response<ImportSessionResponse>, Status> {
        let body = request.into_inner();
        if body.import_id.is_empty() {
            return Err(crate::error::invalid("import_id is required"));
        }
        chunk_check(body.data.len())?;
        let existing = self
            .imports
            .lock()
            .expect("imports")
            .get(&body.import_id)
            .cloned();
        let entry = match existing {
            Some(entry) => entry,
            None => {
                if body.offset != 0 {
                    return Err(session_not_found("import", &body.import_id));
                }
                if !self
                    .supported_apps()
                    .iter()
                    .any(|a| a.eq_ignore_ascii_case(&body.app))
                {
                    return Err(crate::error::unsupported(
                        &format!("teleport.{}", body.app),
                        format!("no teleport provider for {:?}", body.app),
                    ));
                }
                let slot = self.upload_slots.clone().try_acquire_owned().map_err(|_| {
                    status(
                        Code::ResourceExhausted,
                        ErrorReason::LimitExceeded,
                        "too many teleport imports are in progress; try again later",
                    )
                })?;
                let dir = self.staging_dir();
                let private = dir.clone();
                tokio::task::spawn_blocking(move || create_private_dir_all(&private))
                    .await
                    .map_err(|e| crate::error::internal(e.to_string()))?
                    .map_err(|e| io_status(&e, &dir))?;
                let staging = dir.join(format!(
                    "{}.{STAGING_EXTENSION}",
                    crate::util::random_id(12)
                ));
                let file = create_staging_file(&staging)
                    .await
                    .map_err(|e| io_status(&e, &staging))?;
                let entry = Arc::new(tokio::sync::Mutex::new(Import {
                    app: body.app.clone(),
                    received: 0,
                    hasher: Sha256::new(),
                    expires: Instant::now() + DEFAULT_TTL,
                    staged: Some(Staged {
                        file,
                        path: StagingFile(staging),
                        _slot: slot,
                    }),
                }));
                self.imports
                    .lock()
                    .expect("imports")
                    .entry(body.import_id.clone())
                    .or_insert(entry)
                    .clone()
            }
        };
        let mut import = entry.lock().await;
        let Some(staging) = import.staged.as_ref().map(|s| s.path.0.clone()) else {
            return Err(session_not_found("import", &body.import_id));
        };
        let end = body
            .offset
            .checked_add(body.data.len() as u64)
            .ok_or_else(|| offset_mismatch(import.received, body.offset))?;
        let duplicate = if body.offset == import.received {
            if end > self.max_upload_bytes {
                self.finish_import(&body.import_id, &mut import);
                return Err(status(
                    Code::InvalidArgument,
                    ErrorReason::LimitExceeded,
                    format!("the upload is larger than {} bytes", self.max_upload_bytes),
                ));
            }
            if let Err(e) = import.append(&body.data).await {
                self.finish_import(&body.import_id, &mut import);
                return Err(io_status(&e, &staging));
            }
            false
        } else if end <= import.received && !body.commit {
            true
        } else if end == import.received && body.commit {
            // A retried final chunk whose data already landed.
            true
        } else {
            return Err(offset_mismatch(import.received, body.offset));
        };
        import.expires = Instant::now() + DEFAULT_TTL;
        if !body.commit {
            return Ok(Response::new(ImportSessionResponse {
                received_bytes: import.received,
                duplicate,
                result: None,
            }));
        }
        let digest = hex_digest(import.hasher.clone().finalize());
        if body.sha256.is_empty() {
            return Err(crate::error::invalid(
                "sha256 is required on the final chunk",
            ));
        }
        if !digest.eq_ignore_ascii_case(&body.sha256) {
            self.finish_import(&body.import_id, &mut import);
            return Err(StatusBuilder::new(
                Code::FailedPrecondition,
                ErrorReason::ChecksumMismatch,
                format!("bundle sha256 {digest} does not match {}", body.sha256),
            )
            .build());
        }
        if let Err(e) = import.trim().await {
            self.finish_import(&body.import_id, &mut import);
            return Err(io_status(&e, &staging));
        }
        let options = body.options.unwrap_or_default();
        // Opt-in aggregate telemetry: a count per grant state, nothing else.
        crate::telemetry::counters().delivery(&options.broker_grant);
        let receiver = self.receiver.clone();
        let app = import.app.clone();
        let path = staging.clone();
        let import_id = body.import_id.clone();
        let ctx = self.ctx.clone();
        let ledgers = self.ledger.clone();
        let turn = self
            .import_turn
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| crate::error::internal(e.to_string()))?;
        let outcome = tokio::task::spawn_blocking(move || {
            let _turn = turn;
            // S1: a sealed delivery (cua_machine_seal) is unsealed here,
            // before the bundle is parsed at all, so the importer below
            // never sees anything but the plaintext bundle it always has.
            // The guest's existing sha256 check (above, on the raw bytes
            // as received) already covers the sealed wire bytes.
            let sealed = read_sealed(&path)?;
            let delivery = Delivery {
                ledgers: &ledgers,
                import_id: &import_id,
                expires_at_ms: options.expires_at_ms,
            };
            let launch = options.launch_after;
            if let Some(raw) = sealed {
                let envelope = cua_machine_seal::SealedEnvelope::from_bytes(&raw).map_err(|e| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("sealed delivery: {e}"),
                    )
                })?;
                drop(raw);
                let Some(keypair) = ctx.machine_seal() else {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "sealed delivery: this guest has no sealed-delivery key to open it with",
                    ));
                };
                let plaintext = cua_machine_seal::open(
                    &keypair,
                    &import_id,
                    cua_machine_seal::purpose::TELEPORT_BUNDLE,
                    &ctx.seal_replay_guard(),
                    &envelope,
                )
                .map_err(|e| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("sealed delivery: {e}"),
                    )
                })?;
                drop(envelope);
                let cursor = std::io::Cursor::new(&plaintext[..]);
                Ok::<_, std::io::Error>(receiver.import_bundle(cursor, &app, launch, &delivery))
            } else {
                let file = std::fs::File::open(&path)?;
                Ok::<_, std::io::Error>(receiver.import_bundle(file, &app, launch, &delivery))
            }
        })
        .await;
        // Whatever the outcome, the upload was used: a refused one must not
        // keep its credentials on disk or its slot.
        self.finish_import(&body.import_id, &mut import);
        let outcome = outcome
            .map_err(|e| crate::error::internal(e.to_string()))?
            .map_err(|e| io_status(&e, &staging))?;
        if outcome.is_err() {
            crate::telemetry::counters().import_failed();
        }
        let outcome = outcome.map_err(|e| match e {
            cua_spacesd_teleport::ImportError::InvalidBundle(m) => crate::error::invalid(m),
            cua_spacesd_teleport::ImportError::AppMismatch { .. } => {
                crate::error::invalid(e.to_string())
            }
            cua_spacesd_teleport::ImportError::UnknownProvider(_) => {
                crate::error::unsupported(&format!("teleport.{}", body.app), e.to_string())
            }
            cua_spacesd_teleport::ImportError::Failed(m) => {
                status(Code::Internal, ErrorReason::DeliveryFailed, m)
            }
            cua_spacesd_teleport::ImportError::NotLedgered(_) => {
                crate::error::internal(e.to_string())
            }
        })?;
        let mut skipped = Vec::new();
        if options.close_running_app {
            skipped.push(
                "close_running_app: not supported by this driver; close the app first".into(),
            );
        }
        for notice in &outcome.notices {
            skipped.push(format!("notice: {notice}"));
        }
        if let Some(why) = &outcome.launch_error {
            skipped.push(format!("launch: {why}"));
        }
        Ok(Response::new(ImportSessionResponse {
            received_bytes: import.received,
            duplicate,
            result: Some(ImportResult {
                imported: outcome.imported,
                skipped,
                launched: outcome.launched,
            }),
        }))
    }

    async fn begin_receive_files(
        &self,
        request: Request<BeginReceiveFilesRequest>,
    ) -> Result<Response<BeginReceiveFilesResponse>, Status> {
        let body = request.into_inner();
        if body.transfer_id.is_empty() {
            return Err(crate::error::invalid("transfer_id is required"));
        }
        if let Some(existing) = self.transfer_progress(&body.transfer_id).await {
            return Ok(Response::new(existing));
        }
        let rules =
            IgnoreRules::from_patterns(&body.ignore_patterns).map_err(crate::error::invalid)?;
        let mut accepted = Vec::new();
        let mut ignored = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for mut entry in body.entries {
            let rel =
                validate_relative_path(&entry.relative_path).map_err(crate::error::invalid)?;
            if rules.is_ignored(&rel, entry.directory) {
                ignored.push(entry.relative_path.clone());
                continue;
            }
            let normalized = rel.to_string_lossy().replace('\\', "/");
            if !seen.insert(normalized.clone()) {
                return Err(crate::error::invalid(format!(
                    "duplicate entry {normalized:?}"
                )));
            }
            if !entry.directory && entry.sha256.len() != 64 {
                return Err(crate::error::invalid(format!(
                    "{normalized:?}: sha256 (64 hex chars) is required for files"
                )));
            }
            entry.relative_path = normalized;
            accepted.push(entry);
        }
        let mut root = self.downloads();
        if !body.destination_subdir.is_empty() {
            root = root.join(
                validate_relative_path(&body.destination_subdir).map_err(crate::error::invalid)?,
            );
        }
        tokio::fs::create_dir_all(&root)
            .await
            .map_err(|e| io_status(&e, &root))?;
        // Staging inside the destination keeps the final renames on one
        // filesystem.
        let staging_id = crate::util::random_id(9);
        let staging = root.join(format!("{TRANSFER_PREFIX}{staging_id}"));
        let note = self
            .staging_dir()
            .join(format!("{staging_id}.{TRANSFER_EXTENSION}"));
        // Private: a file gets its own mode only when it is published.
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = tokio::fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        let ttl = duration(body.ttl.as_ref())
            .filter(|d| !d.is_zero())
            .unwrap_or(DEFAULT_TTL)
            .min(Duration::from_secs(24 * 3600));
        let count = accepted.len();
        let transfer = Transfer {
            root,
            staging: staging.clone(),
            note: note.clone(),
            accepted,
            ignored,
            received: vec![0; count],
            hashers: vec![Sha256::new(); count],
            outcomes: vec![None; count],
            rules: None,
            conflict: ConflictPolicy::try_from(body.conflict_policy)
                .unwrap_or(ConflictPolicy::Rename),
            honor_gitignore: body.honor_gitignore,
            ttl,
            expires: Instant::now() + ttl,
            closed: false,
        };
        let response = progress(&body.transfer_id, &transfer);
        loop {
            // Before the directory: one that nothing names would stay for good.
            let noted = (note.clone(), staging.clone());
            tokio::task::spawn_blocking(move || note_transfer(&noted.0, &noted.1))
                .await
                .map_err(|e| crate::error::internal(e.to_string()))?
                .map_err(|e| io_status(&e, &note))?;
            if let Err(e) = builder.create(&staging).await {
                let _ = tokio::fs::remove_file(&note).await;
                return Err(io_status(&e, &staging));
            }
            {
                use std::collections::hash_map::Entry;
                let mut transfers = self.transfers.lock().expect("transfers");
                if let Entry::Vacant(entry) = transfers.entry(body.transfer_id.clone()) {
                    entry.insert(Arc::new(tokio::sync::Mutex::new(transfer)));
                    return Ok(Response::new(response));
                }
            }
            // The same transfer was begun by another request meanwhile.
            let _ = tokio::fs::remove_dir(&staging).await;
            let _ = tokio::fs::remove_file(&note).await;
            if let Some(existing) = self.transfer_progress(&body.transfer_id).await {
                return Ok(Response::new(existing));
            }
        }
    }

    async fn receive_files_chunk(
        &self,
        request: Request<ReceiveFilesChunkRequest>,
    ) -> Result<Response<ReceiveFilesChunkResponse>, Status> {
        let body = request.into_inner();
        chunk_check(body.data.len())?;
        let entry = self
            .transfers
            .lock()
            .expect("transfers")
            .get(&body.transfer_id)
            .cloned()
            .ok_or_else(|| session_not_found("transfer", &body.transfer_id))?;
        let mut transfer = entry.lock_owned().await;
        if transfer.closed {
            return Err(session_not_found("transfer", &body.transfer_id));
        }
        let index = body.index as usize;
        let file = transfer
            .accepted
            .get(index)
            .cloned()
            .ok_or_else(|| crate::error::invalid(format!("no accepted entry {index}")))?;
        if file.directory {
            return Err(crate::error::invalid("directories carry no content"));
        }
        let received = transfer.received[index];
        let end = body
            .offset
            .checked_add(body.data.len() as u64)
            .filter(|end| *end <= file.size);
        let Some(end) = end else {
            return Err(StatusBuilder::new(
                Code::InvalidArgument,
                ErrorReason::LimitExceeded,
                format!(
                    "{}: chunk of {} bytes at {} ends past the declared size {}",
                    file.relative_path,
                    body.data.len(),
                    body.offset,
                    file.size
                ),
            )
            .build());
        };
        let duplicate = if body.offset == received {
            // On a blocking thread that holds the transfer: a cancelled
            // request ends with the chunk stored and counted, or neither.
            transfer = tokio::task::spawn_blocking(move || {
                transfer.append(index, &body.data)?;
                Ok::<_, Status>(transfer)
            })
            .await
            .map_err(|e| crate::error::internal(e.to_string()))??;
            false
        } else if end <= received {
            true
        } else {
            return Err(offset_mismatch(received, body.offset));
        };
        transfer.expires = Instant::now() + transfer.ttl;
        Ok(Response::new(ReceiveFilesChunkResponse {
            received_bytes: transfer.received[index],
            duplicate,
        }))
    }

    async fn commit_receive_files(
        &self,
        request: Request<CommitReceiveFilesRequest>,
    ) -> Result<Response<CommitReceiveFilesResponse>, Status> {
        let body = request.into_inner();
        let entry = self
            .transfers
            .lock()
            .expect("transfers")
            .get(&body.transfer_id)
            .cloned()
            .ok_or_else(|| session_not_found("transfer", &body.transfer_id))?;
        let mut transfer = entry.lock_owned().await;
        if transfer.closed {
            return Err(session_not_found("transfer", &body.transfer_id));
        }
        // Verify every file first; nothing is published on a mismatch.
        for (index, file) in transfer.accepted.iter().enumerate() {
            if file.directory {
                continue;
            }
            let digest = hex_digest(transfer.hashers[index].clone().finalize());
            if transfer.received[index] != file.size || !digest.eq_ignore_ascii_case(&file.sha256) {
                return Err(StatusBuilder::new(
                    Code::FailedPrecondition,
                    ErrorReason::ChecksumMismatch,
                    format!(
                        "{}: received {} of {} bytes, sha256 {digest}",
                        file.relative_path, transfer.received[index], file.size
                    ),
                )
                .meta("path", &file.relative_path)
                .build());
            }
        }
        // On a blocking thread that holds the transfer: a cancelled request
        // leaves every entry either moved and noted, or staged.
        let (mut transfer, published) = tokio::task::spawn_blocking(move || {
            let published = transfer.publish();
            (transfer, published)
        })
        .await
        .map_err(|e| crate::error::internal(e.to_string()))?;
        if let Err(error) = published {
            transfer.expires = Instant::now() + transfer.ttl;
            return Err(error);
        }
        let mut files = Vec::new();
        let mut skipped = Vec::new();
        for (file, outcome) in transfer.accepted.iter().zip(&transfer.outcomes) {
            match outcome {
                Some(Outcome::Published(file)) => files.push(file.clone()),
                Some(Outcome::Skipped) => skipped.push(file.relative_path.clone()),
                Some(Outcome::Directory) | None => {}
            }
        }
        transfer.discard().await;
        let destination = transfer.root.display().to_string();
        self.close_transfer(&body.transfer_id, &mut transfer);
        Ok(Response::new(CommitReceiveFilesResponse {
            destination,
            files,
            skipped,
        }))
    }

    async fn wipe_import(
        &self,
        request: Request<WipeImportRequest>,
    ) -> Result<Response<WipeImportResponse>, Status> {
        self.wipe(request.into_inner()).await.map(Response::new)
    }

    async fn abort_receive_files(
        &self,
        request: Request<AbortReceiveFilesRequest>,
    ) -> Result<Response<AbortReceiveFilesResponse>, Status> {
        let body = request.into_inner();
        let entry = self
            .transfers
            .lock()
            .expect("transfers")
            .get(&body.transfer_id)
            .cloned()
            .ok_or_else(|| session_not_found("transfer", &body.transfer_id))?;
        // Still known while this waits: a caller that goes away before its
        // turn leaves a transfer that can be aborted again, or that expires.
        let mut transfer = entry.lock().await;
        if transfer.closed {
            return Err(session_not_found("transfer", &body.transfer_id));
        }
        self.close_transfer(&body.transfer_id, &mut transfer);
        transfer.discard().await;
        Ok(Response::new(AbortReceiveFilesResponse {}))
    }
}

impl TeleportServiceImpl {
    /// `WipeImport`: undo one ledgered import, or all of them.
    pub async fn wipe(&self, body: WipeImportRequest) -> Result<WipeImportResponse, Status> {
        if !body.all && body.import_id.is_empty() {
            return Err(crate::error::invalid(
                "import_id is required unless all is set",
            ));
        }
        let service = self.clone();
        let wiped = tokio::task::spawn_blocking(move || {
            let import_ids = if body.all {
                let (ledgers, unreadable) = service.ledger.list();
                for bad in &unreadable {
                    tracing::warn!(
                        path = %bad.path.display(),
                        error = %bad.error,
                        "unreadable teleport ledger left in place"
                    );
                }
                ledgers.into_iter().map(|l| l.import_id).collect()
            } else {
                vec![body.import_id]
            };
            let mut response = WipeImportResponse::default();
            for import_id in import_ids {
                let report = service
                    .ledger
                    .wipe_and_forget(
                        &import_id,
                        &service.receiver.dest_home,
                        &*service.receiver.host,
                    )
                    .map_err(|e| io_status(&e, service.ledger.root()))?;
                let Some(report) = report else {
                    if body.all {
                        // Expired and swept in the meantime.
                        continue;
                    }
                    return Err(session_not_found("import", &import_id));
                };
                log_wipe(&import_id, &report, "requested");
                response.wiped_import_ids.push(import_id);
                response
                    .removed_paths
                    .extend(report.removed_paths.iter().map(|p| p.display().to_string()));
                response.keychain_items_removed += report.keychain_items_removed;
                response.cookie_rows_removed += report.cookie_rows_removed;
            }
            Ok(response)
        })
        .await
        .map_err(|e| crate::error::internal(e.to_string()))??;
        Ok(wiped)
    }
}

fn progress(id: &str, transfer: &Transfer) -> BeginReceiveFilesResponse {
    BeginReceiveFilesResponse {
        transfer_id: id.to_owned(),
        accepted: transfer.accepted.clone(),
        ignored: transfer.ignored.clone(),
        progress: transfer
            .received
            .iter()
            .enumerate()
            .map(|(index, received)| TransferFileProgress {
                index: index as u32,
                received_bytes: *received,
            })
            .collect(),
        max_chunk_bytes: MAX_CHUNK_BYTES,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ServerConfig;
    use cua_spacesd_teleport::bundle::BundleWriter;
    use cua_spacesd_teleport::{FakeHost, TransferScope};

    struct Harness {
        service: TeleportServiceImpl,
        ctx: ServerContext,
        home: PathBuf,
        data: PathBuf,
        // Read by the Unix-only permission tests.
        #[cfg_attr(not(unix), allow(dead_code))]
        ledger: PathBuf,
        _dirs: Vec<tempfile::TempDir>,
    }

    fn harness() -> Harness {
        let data = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let ledger = data.path().join("ledger");
        let config = ServerConfig {
            data_dir: data.path().to_path_buf(),
            teleport_home: Some(home.path().to_path_buf()),
            teleport_ledger_dir: Some(ledger.clone()),
            ..ServerConfig::default()
        };
        let ctx = ServerContext::new(config, None);
        let receiver = Arc::new(Receiver::with_host(
            home.path().to_path_buf(),
            Arc::new(FakeHost::new()),
        ));
        Harness {
            service: TeleportServiceImpl::new(ctx.clone(), receiver),
            ctx,
            home: home.path().to_path_buf(),
            data: data.path().to_path_buf(),
            ledger,
            _dirs: vec![data, home],
        }
    }

    /// A Chrome bundle that holds the profile file `name`.
    fn bundle(name: &str) -> Vec<u8> {
        let mut w = BundleWriter::new(Vec::new(), "chrome", "Chrome", TransferScope::FullProfile);
        w.add_bytes("tabs.json", 0o644, b"[]").unwrap();
        w.add_bytes(
            format!(".config/google-chrome/Default/{name}"),
            0o600,
            b"cookie-bytes",
        )
        .unwrap();
        w.finish().unwrap()
    }

    async fn import(h: &Harness, id: &str, name: &str, expires_at_ms: u64) -> ImportResult {
        import_with_grant(h, id, name, expires_at_ms, "").await
    }

    /// Session deliveries are counted by grant state on arrival (opt-in
    /// aggregate telemetry), and nothing about them is kept.
    #[tokio::test]
    async fn deliveries_are_counted_by_broker_grant_presence() {
        let h = harness();
        let before = crate::telemetry::counters().peek();
        import_with_grant(&h, "imp-absent", "Sessions/a", 0, "").await;
        import_with_grant(&h, "imp-present", "Sessions/b", 0, "keyvault").await;
        let after = crate::telemetry::counters().peek();
        assert!(after.grant_absent > before.grant_absent);
        assert!(after.grant_present > before.grant_present);
    }

    async fn import_with_grant(
        h: &Harness,
        id: &str,
        name: &str,
        expires_at_ms: u64,
        broker_grant: &str,
    ) -> ImportResult {
        let bytes = bundle(name);
        let sha = hex_digest(Sha256::digest(&bytes));
        let half = bytes.len() / 2;
        let chunk = |offset: usize, end: usize, commit: bool| ImportSessionRequest {
            import_id: id.into(),
            app: "chrome".into(),
            offset: offset as u64,
            data: bytes[offset..end].to_vec(),
            commit,
            sha256: if commit { sha.clone() } else { String::new() },
            options: Some(ImportOptions {
                expires_at_ms,
                broker_grant: broker_grant.into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        h.service
            .import_session(Request::new(chunk(0, half, false)))
            .await
            .unwrap();
        h.service
            .import_session(Request::new(chunk(half, bytes.len(), true)))
            .await
            .unwrap()
            .into_inner()
            .result
            .unwrap()
    }

    fn home_files(home: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![home.to_path_buf()];
        let mut budget = 10_000;
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                budget -= 1;
                assert!(budget > 0, "runaway walk");
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    out.push(path);
                }
            }
        }
        out.sort();
        out
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[tokio::test]
    async fn wipe_removes_exactly_what_the_import_wrote() {
        let h = harness();
        std::fs::write(h.home.join("preexisting"), b"keep").unwrap();
        import(&h, "imp-1", "Cookies", 0).await;
        let store = h.service.ledger_store().clone();
        let ledger = store.read("imp-1").unwrap().expect("ledger written");
        assert_eq!(ledger.provider, "chrome");
        // The cookies, and the note that a signed-in browser is available.
        assert_eq!(ledger.files.len(), 2, "{:?}", ledger.files);
        assert!(ledger.files[0].path.ends_with("Default/Cookies"));
        assert!(ledger.files[1]
            .path
            .ends_with(".cua/teleport/signed-in-browser.json"));
        #[cfg(unix)]
        {
            assert_eq!(mode(&h.ledger), 0o700);
            assert_eq!(mode(&store.path_for("imp-1")), 0o600);
        }
        let response = h
            .service
            .wipe_import(Request::new(WipeImportRequest {
                import_id: "imp-1".into(),
                all: false,
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(response.wiped_import_ids, ["imp-1"]);
        assert!(response
            .removed_paths
            .contains(&ledger.files[0].path.display().to_string()));
        assert_eq!(response.keychain_items_removed, 0);
        assert_eq!(home_files(&h.home), vec![h.home.join("preexisting")]);
        assert_eq!(std::fs::read_dir(&h.home).unwrap().count(), 1);
        assert!(store.read("imp-1").unwrap().is_none(), "ledger removed");
    }

    #[tokio::test]
    async fn unknown_import_is_not_found() {
        let h = harness();
        let error = h
            .service
            .wipe_import(Request::new(WipeImportRequest {
                import_id: "nope".into(),
                all: false,
            }))
            .await
            .unwrap_err();
        assert_eq!(error.code(), Code::NotFound);
        assert_eq!(
            crate::error::error_info(&error).map(|i| i.reason),
            Some(ErrorReason::SessionNotFound as i32)
        );
        let error = h
            .service
            .wipe_import(Request::new(WipeImportRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(error.code(), Code::InvalidArgument);
    }

    #[tokio::test]
    async fn wipe_all_wipes_every_ledger() {
        let h = harness();
        import(&h, "a", "Sessions/A", 0).await;
        import(&h, "b", "Sessions/B", 0).await;
        let mut response = h
            .service
            .wipe_import(Request::new(WipeImportRequest {
                import_id: String::new(),
                all: true,
            }))
            .await
            .unwrap()
            .into_inner();
        response.wiped_import_ids.sort();
        assert_eq!(response.wiped_import_ids, ["a", "b"]);
        assert!(home_files(&h.home).is_empty());
        assert!(h.service.ledger_store().list().0.is_empty());
    }

    #[tokio::test]
    async fn ttl_sweep_wipes_expired_but_not_live_imports() {
        let h = harness();
        let now = now_ms();
        import(&h, "old", "Sessions/Old", now + 1_000).await;
        import(&h, "live", "Sessions/Live", now + 3_600_000).await;
        import(&h, "forever", "Sessions/Forever", 0).await;
        let wiped = h.service.sweep_ledgers(now + 2_000).await;
        assert_eq!(wiped, ["old"]);
        let files = home_files(&h.home);
        // Two session files, and the note the live imports still stand behind.
        assert_eq!(files.len(), 3, "{files:?}");
        assert!(files.iter().all(|f| !f.ends_with("Sessions/Old")));
        let store = h.service.ledger_store();
        assert!(store.read("old").unwrap().is_none());
        assert!(store.read("live").unwrap().is_some());
        assert!(store.read("forever").unwrap().is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn staging_is_private_and_exclusive() {
        let h = harness();
        let bytes = bundle("Cookies");
        h.service
            .import_session(Request::new(ImportSessionRequest {
                import_id: "s".into(),
                app: "chrome".into(),
                data: bytes[..10].to_vec(),
                ..Default::default()
            }))
            .await
            .unwrap();
        let dir = h.data.join("teleport");
        assert_eq!(mode(&dir), 0o700);
        let staged: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "bundle"))
            .collect();
        assert_eq!(staged.len(), 1);
        assert_eq!(mode(&staged[0]), 0o600);
        // O_EXCL: an existing path (a planted file or symlink) is refused.
        let error = create_staging_file(&staged[0]).await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    }

    /// Sends `envelope`'s wire bytes as the whole import (single chunk,
    /// committed) and returns the raw response (so callers can assert on
    /// success or on the exact refusal).
    async fn import_sealed(
        h: &Harness,
        id: &str,
        app: &str,
        envelope: &cua_machine_seal::SealedEnvelope,
    ) -> Result<ImportResult, tonic::Status> {
        let wire = envelope.to_bytes();
        let sha = hex_digest(Sha256::digest(&wire));
        h.service
            .import_session(Request::new(ImportSessionRequest {
                import_id: id.into(),
                app: app.into(),
                offset: 0,
                data: wire,
                commit: true,
                sha256: sha,
                options: Some(ImportOptions::default()),
                ..Default::default()
            }))
            .await
            .map(|r| r.into_inner().result.unwrap())
    }

    #[tokio::test]
    async fn a_sealed_import_is_unsealed_before_parsing() {
        let h = harness();
        let keypair = h.ctx.machine_seal().expect("guest generated a key");
        let bytes = bundle("Cookies");
        let envelope = cua_machine_seal::seal(
            keypair.public(),
            "sealed-1",
            cua_machine_seal::purpose::TELEPORT_BUNDLE,
            &bytes,
        )
        .unwrap();
        let result = import_sealed(&h, "sealed-1", "chrome", &envelope)
            .await
            .unwrap();
        assert!(!result.imported.is_empty(), "{result:?}");
        // The real, decrypted content landed, exactly like a plaintext
        // import would have: the importer never saw ciphertext.
        assert!(home_files(&h.home)
            .iter()
            .any(|p| p.to_string_lossy().contains("Cookies")));
    }

    #[tokio::test]
    async fn a_sealed_import_with_the_wrong_key_is_refused() {
        let h = harness();
        // Sealed to a key this guest did not generate: it cannot open it.
        let other = cua_machine_seal::MachineKeypair::generate();
        let bytes = bundle("Cookies");
        let envelope = cua_machine_seal::seal(
            other.public(),
            "sealed-2",
            cua_machine_seal::purpose::TELEPORT_BUNDLE,
            &bytes,
        )
        .unwrap();
        let status = import_sealed(&h, "sealed-2", "chrome", &envelope)
            .await
            .unwrap_err();
        assert_eq!(status.code(), Code::InvalidArgument);
        assert!(
            status.message().contains("sealed delivery"),
            "{}",
            status.message()
        );
        // Nothing was imported.
        assert!(home_files(&h.home).is_empty());
    }

    #[tokio::test]
    async fn a_tampered_sealed_import_is_refused() {
        let h = harness();
        let keypair = h.ctx.machine_seal().expect("guest generated a key");
        let bytes = bundle("Cookies");
        let mut envelope = cua_machine_seal::seal(
            keypair.public(),
            "sealed-3",
            cua_machine_seal::purpose::TELEPORT_BUNDLE,
            &bytes,
        )
        .unwrap();
        // Flip a bit in the ciphertext, then re-derive a wire form whose
        // own sha256 the guest's integrity check will still accept (it
        // checks the bytes it received, not the plaintext): this proves
        // the AEAD tag, not just the outer checksum, guards the content.
        let mut wire = envelope.to_bytes();
        let last = wire.len() - 1;
        wire[last] ^= 1;
        envelope = cua_machine_seal::SealedEnvelope::from_bytes(&wire).unwrap();
        let status = import_sealed(&h, "sealed-3", "chrome", &envelope)
            .await
            .unwrap_err();
        assert_eq!(status.code(), Code::InvalidArgument);
        assert!(home_files(&h.home).is_empty());
    }

    fn staged(h: &Harness) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(h.data.join("teleport")) else {
            return Vec::new();
        };
        entries
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == STAGING_EXTENSION))
            .collect()
    }

    async fn send_chunk(
        h: &Harness,
        id: &str,
        offset: u64,
        data: &[u8],
        sha256: Option<String>,
    ) -> Result<ImportSessionResponse, Status> {
        h.service
            .import_session(Request::new(ImportSessionRequest {
                import_id: id.into(),
                app: "chrome".into(),
                offset,
                data: data.to_vec(),
                commit: sha256.is_some(),
                sha256: sha256.unwrap_or_default(),
                ..Default::default()
            }))
            .await
            .map(Response::into_inner)
    }

    fn reason(status: &Status) -> Option<i32> {
        crate::error::error_info(status).map(|i| i.reason)
    }

    #[tokio::test]
    async fn an_upload_past_the_cap_is_refused_and_discarded() {
        let mut h = harness();
        h.service.max_upload_bytes = 100;
        send_chunk(&h, "big", 0, &[1; 60], None).await.unwrap();
        // Exactly the cap is fine.
        send_chunk(&h, "big", 60, &[1; 40], None).await.unwrap();
        assert_eq!(staged(&h).len(), 1);
        let error = send_chunk(&h, "big", 100, &[1; 1], None).await.unwrap_err();
        assert_eq!(error.code(), Code::InvalidArgument);
        assert_eq!(reason(&error), Some(ErrorReason::LimitExceeded as i32));
        assert!(staged(&h).is_empty());
        assert_eq!(
            h.service.upload_slots.available_permits(),
            MAX_ACTIVE_UPLOADS
        );
        let error = send_chunk(&h, "big", 100, &[1; 1], None).await.unwrap_err();
        assert_eq!(error.code(), Code::NotFound);
    }

    #[tokio::test]
    async fn an_offset_that_overflows_is_a_mismatch() {
        let h = harness();
        send_chunk(&h, "o", 0, &[1; 10], None).await.unwrap();
        let error = send_chunk(&h, "o", u64::MAX, &[1; 10], None)
            .await
            .unwrap_err();
        assert_eq!(reason(&error), Some(ErrorReason::OffsetMismatch as i32));
    }

    #[tokio::test]
    async fn active_uploads_are_limited() {
        let h = harness();
        for i in 0..MAX_ACTIVE_UPLOADS {
            send_chunk(&h, &format!("up-{i}"), 0, b"x", None)
                .await
                .unwrap();
        }
        let error = send_chunk(&h, "one-more", 0, b"x", None).await.unwrap_err();
        assert_eq!(error.code(), Code::ResourceExhausted);
        assert_eq!(reason(&error), Some(ErrorReason::LimitExceeded as i32));
        assert_eq!(staged(&h).len(), MAX_ACTIVE_UPLOADS);
        // The ones in progress go on, and one that ends makes room.
        send_chunk(&h, "up-1", 1, b"y", None).await.unwrap();
        send_chunk(&h, "up-0", 1, b"", Some("0".repeat(64)))
            .await
            .unwrap_err();
        send_chunk(&h, "one-more", 0, b"x", None).await.unwrap();
    }

    /// The sweep and requests waiting for an import keep a reference to it
    /// after it ended. Its slot and its plaintext file must not wait for them.
    #[tokio::test]
    async fn an_ended_upload_someone_still_refers_to_frees_its_slot_and_file() {
        let h = harness();
        for i in 0..MAX_ACTIVE_UPLOADS {
            send_chunk(&h, &format!("up-{i}"), 0, b"x", None)
                .await
                .unwrap();
        }
        let held = h.service.imports.lock().unwrap()["up-0"].clone();
        send_chunk(&h, "up-0", 1, b"", Some("0".repeat(64)))
            .await
            .unwrap_err();
        assert_eq!(staged(&h).len(), MAX_ACTIVE_UPLOADS - 1);
        assert_eq!(h.service.upload_slots.available_permits(), 1);
        send_chunk(&h, "one-more", 0, b"x", None).await.unwrap();
        drop(held);
        assert_eq!(staged(&h).len(), MAX_ACTIVE_UPLOADS);
    }

    #[tokio::test]
    async fn an_expired_upload_frees_its_slot_and_file() {
        let h = harness();
        send_chunk(&h, "idle", 0, b"x", None).await.unwrap();
        let entry = h.service.imports.lock().unwrap()["idle"].clone();
        entry.lock().await.expires = Instant::now();
        h.service.sweep().await;
        // Still referred to, as by a request that waits for it.
        assert!(entry.lock().await.staged.is_none());
        assert!(staged(&h).is_empty());
        assert_eq!(
            h.service.upload_slots.available_permits(),
            MAX_ACTIVE_UPLOADS
        );
    }

    #[tokio::test]
    async fn finished_and_refused_imports_leave_nothing_staged() {
        let h = harness();
        import(&h, "good", "Cookies", 0).await;
        let sealed = [&cua_machine_seal::MAGIC[..], b"garbage"].concat();
        for (id, bytes) in [("bad", &b"not a bundle"[..]), ("bad-seal", &sealed)] {
            let sha = hex_digest(Sha256::digest(bytes));
            let error = send_chunk(&h, id, 0, bytes, Some(sha)).await.unwrap_err();
            assert_eq!(error.code(), Code::InvalidArgument, "{id}");
        }
        assert!(staged(&h).is_empty());
        assert!(h.service.imports.lock().unwrap().is_empty());
        assert_eq!(
            h.service.upload_slots.available_permits(),
            MAX_ACTIVE_UPLOADS
        );
    }

    /// A request cancelled in the middle of a write leaves bytes behind that
    /// were never acknowledged; the retry replaces them.
    #[tokio::test]
    async fn leftovers_of_a_cancelled_chunk_are_overwritten() {
        let h = harness();
        let bytes = bundle("Cookies");
        let sha = hex_digest(Sha256::digest(&bytes));
        send_chunk(&h, "c", 0, &bytes[..100], None).await.unwrap();
        let entry = h.service.imports.lock().unwrap()["c"].clone();
        {
            let mut import = entry.lock().await;
            let junk = vec![0xff; bytes.len() * 2];
            import.file().unwrap().write_all(&junk).await.unwrap();
        }
        drop(entry);
        let response = send_chunk(&h, "c", 100, &bytes[100..], Some(sha))
            .await
            .unwrap();
        assert!(!response.result.unwrap().imported.is_empty());
    }

    #[tokio::test]
    async fn an_oversized_sealed_delivery_is_refused_before_it_is_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sealed");
        std::fs::write(&path, cua_machine_seal::MAGIC).unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_len(MAX_SEALED_BYTES + 1).unwrap();
        let error = read_sealed(&path).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[tokio::test]
    async fn startup_removes_uploads_a_crash_left_behind() {
        let mut h = harness();
        import(&h, "kept", "Cookies", 0).await;
        let dir = h.data.join("teleport");
        std::fs::create_dir_all(dir.join("ledger")).unwrap();
        std::fs::write(dir.join("ledger").join("x.json"), b"{}").unwrap();
        std::fs::write(dir.join("crashed.bundle"), b"cookies").unwrap();
        #[cfg(unix)]
        {
            std::fs::write(h.data.join("outside"), b"keep").unwrap();
            std::os::unix::fs::symlink(h.data.join("outside"), dir.join("link.bundle")).unwrap();
        }
        h.service = TeleportServiceImpl::new(h.ctx.clone(), h.service.receiver.clone());
        // Gone as soon as the service exists, not at some later sweep.
        assert!(staged(&h).is_empty());
        assert!(dir.join("ledger").join("x.json").exists());
        #[cfg(unix)]
        assert!(h.data.join("outside").exists());
        assert!(h.service.ledger_store().read("kept").unwrap().is_some());
    }

    fn transfer_of(name: &str, content: &[u8]) -> BeginReceiveFilesRequest {
        BeginReceiveFilesRequest {
            transfer_id: "t".into(),
            entries: vec![TransferEntry {
                relative_path: name.into(),
                size: content.len() as u64,
                sha256: hex_digest(Sha256::digest(content)),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn part(offset: u64, data: &[u8]) -> Request<ReceiveFilesChunkRequest> {
        Request::new(ReceiveFilesChunkRequest {
            transfer_id: "t".into(),
            offset,
            data: data.to_vec(),
            ..Default::default()
        })
    }

    fn commit() -> Request<CommitReceiveFilesRequest> {
        Request::new(CommitReceiveFilesRequest {
            transfer_id: "t".into(),
        })
    }

    /// The staging directories in the folder that transfers land in.
    fn staging_dirs(h: &Harness) -> Vec<PathBuf> {
        let entries = std::fs::read_dir(h.service.downloads()).unwrap().flatten();
        entries
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".cua-transfer-")
            })
            .map(|e| e.path())
            .collect()
    }

    fn receiving() -> Harness {
        let mut h = harness();
        let downloads = tempfile::tempdir().unwrap();
        let config = ServerConfig {
            downloads_dir: Some(downloads.path().to_path_buf()),
            ..h.ctx.config().clone()
        };
        h._dirs.push(downloads);
        let ctx = ServerContext::new(config, None);
        h.service = TeleportServiceImpl::new(ctx.clone(), h.service.receiver.clone());
        h.ctx = ctx;
        h
    }

    /// What is in the directory of uploads and notes beside the ledgers.
    fn notes(h: &Harness) -> usize {
        std::fs::read_dir(h.data.join("teleport")).map_or(0, |d| d.count())
    }

    #[tokio::test]
    async fn startup_removes_transfers_a_crash_left_behind() {
        let mut h = receiving();
        let mut begin = transfer_of("f", b"content");
        begin.destination_subdir = "some/folder".into();
        h.service
            .begin_receive_files(Request::new(begin))
            .await
            .unwrap();
        h.service
            .receive_files_chunk(part(0, b"cont"))
            .await
            .unwrap();
        let folder = h.service.downloads().join("some/folder");
        std::fs::write(folder.join("mine"), b"keep").unwrap();
        let names = || -> Vec<_> {
            let entries = std::fs::read_dir(&folder).unwrap();
            entries.map(|e| e.unwrap().file_name()).collect()
        };
        assert_eq!(names().len(), 2);
        // A new spacesd knows no transfer of the old one.
        h.service = TeleportServiceImpl::new(h.ctx.clone(), h.service.receiver.clone());
        assert_eq!(names(), ["mine"]);
        assert_eq!(notes(&h), 0);
    }

    #[tokio::test]
    async fn a_transfer_is_noted_until_it_ends() {
        let h = receiving();
        let begin = || Request::new(transfer_of("f", b"content"));
        h.service.begin_receive_files(begin()).await.unwrap();
        assert_eq!(notes(&h), 1, "one while it is under way");
        h.service
            .receive_files_chunk(part(0, b"content"))
            .await
            .unwrap();
        h.service.commit_receive_files(commit()).await.unwrap();
        h.service.begin_receive_files(begin()).await.unwrap();
        h.service.abort_receive_files(abort()).await.unwrap();
        let (one, two) = tokio::join!(
            h.service.begin_receive_files(begin()),
            h.service.begin_receive_files(begin()),
        );
        one.and(two).unwrap();
        h.service.abort_receive_files(abort()).await.unwrap();
        assert_eq!(notes(&h), 0);
    }

    /// A note is only believed about a directory with its own id.
    #[tokio::test]
    async fn a_note_that_names_another_directory_deletes_nothing() {
        let mut h = receiving();
        let theirs = h.service.downloads().join("theirs");
        std::fs::create_dir_all(&theirs).unwrap();
        let dir = h.data.join("teleport");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("abc.transfer"), theirs.to_str().unwrap()).unwrap();
        std::fs::write(dir.join("def.transfer"), b"").unwrap();
        h.service = TeleportServiceImpl::new(h.ctx.clone(), h.service.receiver.clone());
        assert!(theirs.is_dir());
        assert_eq!(notes(&h), 0);
    }

    #[tokio::test]
    async fn a_commit_that_failed_halfway_can_be_repeated() {
        let h = receiving();
        let mut begin = transfer_of("first.txt", b"one");
        begin
            .entries
            .extend(transfer_of("dir/second.txt", b"two").entries);
        h.service
            .begin_receive_files(Request::new(begin))
            .await
            .unwrap();
        h.service
            .receive_files_chunk(part(0, b"one"))
            .await
            .unwrap();
        let mut second = part(0, b"two");
        second.get_mut().index = 1;
        h.service.receive_files_chunk(second).await.unwrap();
        // The second file has no place to go, for now.
        let blocker = h.service.downloads().join("dir");
        std::fs::write(&blocker, b"").unwrap();
        assert!(h.service.commit_receive_files(commit()).await.is_err());
        std::fs::remove_file(&blocker).unwrap();
        let done = h.service.commit_receive_files(commit()).await.unwrap();
        let read = |f: &ReceivedFile| std::fs::read_to_string(&f.path).unwrap();
        let contents: Vec<_> = done.get_ref().files.iter().map(read).collect();
        assert_eq!(contents, ["one", "two"]);
        assert!(staging_dirs(&h).is_empty());
    }

    #[tokio::test]
    async fn what_a_failed_chunk_left_behind_is_not_published() {
        let h = receiving();
        let begin = transfer_of("notes.txt", b"hello world");
        h.service
            .begin_receive_files(Request::new(begin))
            .await
            .unwrap();
        h.service
            .receive_files_chunk(part(0, b"hello"))
            .await
            .unwrap();
        // The next chunk got half way when the disk filled up.
        let mut file = std::fs::File::options()
            .append(true)
            .open(staging_dirs(&h)[0].join("0"))
            .unwrap();
        std::io::Write::write_all(&mut file, b" wo").unwrap();
        h.service
            .receive_files_chunk(part(5, b" world"))
            .await
            .unwrap();
        let done = h.service.commit_receive_files(commit()).await.unwrap();
        let path = &done.get_ref().files[0].path;
        assert_eq!(std::fs::read_to_string(path).unwrap(), "hello world");
    }

    #[tokio::test]
    async fn a_chunk_past_every_offset_is_refused() {
        let h = receiving();
        let begin = transfer_of("f", b"content");
        h.service
            .begin_receive_files(Request::new(begin))
            .await
            .unwrap();
        let refused = h.service.receive_files_chunk(part(u64::MAX, b"lost")).await;
        assert_eq!(refused.unwrap_err().code(), Code::InvalidArgument);
    }

    #[tokio::test]
    async fn a_modification_time_that_does_not_exist_is_no_reason_to_stop() {
        let h = receiving();
        let mut begin = transfer_of("f", b"content");
        begin.entries[0].modified_at = Some(cua_proto::wkt::Timestamp {
            seconds: i64::MAX,
            nanos: i32::MAX,
        });
        h.service
            .begin_receive_files(Request::new(begin))
            .await
            .unwrap();
        h.service
            .receive_files_chunk(part(0, b"content"))
            .await
            .unwrap();
        let done = h.service.commit_receive_files(commit()).await.unwrap();
        assert_eq!(done.get_ref().files.len(), 1);
        assert!(staging_dirs(&h).is_empty());
    }

    #[tokio::test]
    async fn a_transfer_begun_twice_at_once_stages_once() {
        let h = receiving();
        let begin = || {
            let request = Request::new(transfer_of("f", b"content"));
            h.service.begin_receive_files(request)
        };
        let (one, two) = tokio::join!(begin(), begin());
        assert_eq!(one.unwrap().into_inner(), two.unwrap().into_inner());
        assert_eq!(staging_dirs(&h).len(), 1);
    }

    #[tokio::test]
    async fn names_that_differ_only_in_case_keep_their_own_content() {
        let h = receiving();
        let mut begin = transfer_of("Notes.txt", b"one");
        begin
            .entries
            .extend(transfer_of("notes.txt", b"the second").entries);
        h.service
            .begin_receive_files(Request::new(begin))
            .await
            .unwrap();
        for (index, data) in [b"one".as_slice(), b"the second"].into_iter().enumerate() {
            let mut chunk = part(0, data);
            chunk.get_mut().index = index as u32;
            h.service.receive_files_chunk(chunk).await.unwrap();
        }
        let done = h.service.commit_receive_files(commit()).await.unwrap();
        let read = |f: &ReceivedFile| std::fs::read_to_string(&f.path).unwrap();
        let contents: Vec<_> = done.get_ref().files.iter().map(read).collect();
        assert_eq!(contents, ["one", "the second"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn transfers_of_one_name_at_once_do_not_replace_each_other() {
        let h = receiving();
        for round in 0..20 {
            let mut names = Vec::new();
            for n in 0..8 {
                let content = format!("{round} {n}");
                let mut begin = transfer_of(&format!("{round}.txt"), content.as_bytes());
                begin.transfer_id = content.clone();
                let mut chunk = part(0, content.as_bytes());
                chunk.get_mut().transfer_id = content.clone();
                h.service
                    .begin_receive_files(Request::new(begin))
                    .await
                    .unwrap();
                h.service.receive_files_chunk(chunk).await.unwrap();
                names.push(content);
            }
            let together = Arc::new(tokio::sync::Barrier::new(names.len()));
            let commits: Vec<_> = names
                .into_iter()
                .map(|content| {
                    let (service, together) = (h.service.clone(), together.clone());
                    tokio::spawn(async move {
                        let mut request = commit();
                        request.get_mut().transfer_id = content.clone();
                        together.wait().await;
                        let done = service.commit_receive_files(request).await.unwrap();
                        (done.get_ref().files[0].path.clone(), content)
                    })
                })
                .collect();
            for task in commits {
                let (path, content) = task.await.unwrap();
                assert_eq!(std::fs::read_to_string(&path).unwrap(), content, "{path}");
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_that_leads_nowhere_is_not_replaced() {
        for policy in [ConflictPolicy::Skip, ConflictPolicy::Rename] {
            let h = receiving();
            let link = h.service.downloads().join("f");
            std::os::unix::fs::symlink("gone", &link).unwrap();
            let mut begin = transfer_of("f", b"content");
            begin.conflict_policy = policy as i32;
            h.service
                .begin_receive_files(Request::new(begin))
                .await
                .unwrap();
            h.service
                .receive_files_chunk(part(0, b"content"))
                .await
                .unwrap();
            let done = h.service.commit_receive_files(commit()).await.unwrap();
            assert_eq!(std::fs::read_link(&link).unwrap(), Path::new("gone"));
            let skipped = policy == ConflictPolicy::Skip;
            assert_eq!(done.get_ref().skipped.len(), usize::from(skipped));
            assert_eq!(done.get_ref().files.len(), usize::from(!skipped));
        }
    }

    fn abort() -> Request<AbortReceiveFilesRequest> {
        Request::new(AbortReceiveFilesRequest {
            transfer_id: "t".into(),
        })
    }

    /// The transfer that has id `t` now.
    fn current(h: &Harness) -> Arc<tokio::sync::Mutex<Transfer>> {
        h.service.transfers.lock().unwrap()["t"].clone()
    }

    #[tokio::test]
    async fn an_abort_whose_caller_went_away_can_be_repeated() {
        let h = receiving();
        let begin = transfer_of("f", b"content");
        h.service
            .begin_receive_files(Request::new(begin))
            .await
            .unwrap();
        let entry = current(&h);
        let busy = entry.lock().await;
        let gone = h.service.abort_receive_files(abort());
        assert!(tokio::time::timeout(Duration::from_millis(50), gone)
            .await
            .is_err());
        drop(busy);
        assert_eq!(staging_dirs(&h).len(), 1);
        h.service.abort_receive_files(abort()).await.unwrap();
        assert!(staging_dirs(&h).is_empty());
        let again = h.service.abort_receive_files(abort()).await.unwrap_err();
        assert_eq!(again.code(), Code::NotFound);
    }

    /// A commit, an abort and a new begin of one id, waiting in that order.
    #[tokio::test]
    async fn a_transfer_that_ends_leaves_the_next_one_of_its_id_alone() {
        let h = receiving();
        let begin = || Request::new(transfer_of("f", b"content"));
        h.service.begin_receive_files(begin()).await.unwrap();
        h.service
            .receive_files_chunk(part(0, b"content"))
            .await
            .unwrap();
        let entry = current(&h);
        let busy = entry.clone().lock_owned().await;
        let release = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            drop(busy);
        };
        let (committed, _, begun, ()) = tokio::join!(
            h.service.commit_receive_files(commit()),
            h.service.abort_receive_files(abort()),
            h.service.begin_receive_files(begin()),
            release,
        );
        assert_eq!(committed.unwrap().into_inner().files.len(), 1);
        begun.unwrap();
        assert!(!Arc::ptr_eq(&entry, &current(&h)), "a transfer of its own");
        h.service
            .receive_files_chunk(part(0, b"content"))
            .await
            .unwrap();
        let second = h.service.commit_receive_files(commit()).await.unwrap();
        assert!(second.into_inner().files[0].path.ends_with("f (1)"));
        assert!(staging_dirs(&h).is_empty());
    }

    /// Lines git skips must not end the transfer or switch off the others.
    #[tokio::test]
    async fn an_odd_gitignore_still_leaves_out_what_it_names() {
        let h = receiving();
        let ignore: &[u8] = b"[z-a]\ncaf\xe9\nsecret.txt\n";
        let mut begin = transfer_of(".gitignore", ignore);
        begin
            .entries
            .extend(transfer_of("secret.txt", b"key").entries);
        begin.honor_gitignore = true;
        h.service
            .begin_receive_files(Request::new(begin))
            .await
            .unwrap();
        for (index, data) in [ignore, b"key"].into_iter().enumerate() {
            let mut chunk = part(0, data);
            chunk.get_mut().index = index as u32;
            h.service.receive_files_chunk(chunk).await.unwrap();
        }
        let done = h.service.commit_receive_files(commit()).await.unwrap();
        let done = done.into_inner();
        assert_eq!(done.skipped, ["secret.txt"]);
        assert_eq!(done.files.len(), 1);
        assert!(!h.service.downloads().join("secret.txt").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn files_on_their_way_are_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let h = receiving();
        let begin = transfer_of("f", b"content");
        h.service
            .begin_receive_files(Request::new(begin))
            .await
            .unwrap();
        let mode = std::fs::metadata(&staging_dirs(&h)[0])
            .unwrap()
            .permissions();
        assert_eq!(mode.mode() & 0o777, 0o700);
    }
}
