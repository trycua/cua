// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The drive as a filesystem: inodes, directories, streaming reads and
//! spooled writes, shared by every mount (NFS on macOS, FUSE on Linux, and
//! the FSKit module once it is signed).
//!
//! Every operation runs as one [`Session`], so the access rules, the audit
//! log and the secret scanner apply exactly as they do to tool calls.
//!
//! - **Reads** pin the file's current version when first read and stream
//!   ranges of it through the [`Streamer`] (block cache and read-ahead on a
//!   remote backend). A concurrent write elsewhere never mixes contents;
//!   the next read after the change is seen reads the new version.
//! - **Writes** go to a local spool file (`<state>/spool`). The spool is
//!   uploaded (multipart on S3) when the file is closed or flushed (FUSE),
//!   or after [`UPLOAD_IDLE`] without writes (NFS has no close). Until it
//!   lands, reads and listings see the spool.
//! - **Conflicts**: if the file changed in the store since the spool was
//!   based on it, the store's version is copied to a visible conflict copy
//!   first, then the local write lands as the current version (last writer
//!   wins). Both stay in the file's history.
//! - **Listings** are cached per folder and invalidated by local changes,
//!   by the change feed and by a change of the grants, with [`DIR_TTL`] as a
//!   safety net.
//! - Finder metadata (`.DS_Store`, `._*`) stays on this machine
//!   (`<state>/local`) and never uploads.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use crate::acl::Grant;
use crate::backend::{Condition, MAX_OBJECT, ObjectMeta};
use crate::cache::BlockCache;
use crate::drive::{
    Change, ChangeSink, FOLDER_MARKER, is_internal, is_internal_name, is_placeholder,
};
use crate::feed::{Conflict, Feed, FeedEntry, RemoteListener, conflict_path};
use crate::fs::Temp;
use crate::path::{self, check_portable, fold_component};
use crate::stream::Streamer;
use crate::{Context, Drive, Error, Mode, Result, Session, now_ms};

/// The root's inode.
pub const ROOT: u64 = 1;
/// How long a folder listing is trusted without an invalidation.
pub const DIR_TTL: Duration = Duration::from_secs(15);
/// How long a pinned version is trusted without an invalidation.
pub const PIN_TTL: Duration = Duration::from_secs(30);
/// Quiet time after the last write before a spool uploads (mounts without
/// a close signal).
pub const UPLOAD_IDLE: Duration = Duration::from_millis(1500);
/// How often an upload starts over because the file changed in the store.
const UPLOAD_TRIES: usize = 8;
/// How long [`Vfs::upload_idle`] leaves a file alone after its upload failed.
const UPLOAD_RETRY: Duration = Duration::from_secs(30);
/// How long [`Vfs::set_context`] waits for pending writes to land before it
/// changes the view without them.
const LAND_BEFORE_SWITCH: Duration = Duration::from_secs(5);
/// How long one file operation served to a mount (a Space's NFS or FUSE
/// mount, this machine's own) may take before it is answered with an I/O
/// error. Most operations wait on the store, and with replication on, on
/// the other computer: while sync has stalled they would wait for as long
/// as it does. A guest's NFS client gives up on a request after its
/// `timeo` (5 s), retransmits it and keeps the folder busy meanwhile, and
/// declares the whole mount dead after `deadtimeout` (30 s): a `mkdir`
/// behind a busy listing then waits past every caller's timeout, and the
/// mount goes away. Answering each request within this keeps the mount
/// alive; the call fails fast with EIO and works again once sync does.
pub const OP_DEADLINE: Duration = Duration::from_secs(4);
/// [`OP_DEADLINE`] for a request that uploads a file (FUSE's close and
/// fsync): an upload of a large file takes longer, and nothing in a FUSE
/// client gives up on its own.
pub const FLUSH_DEADLINE: Duration = Duration::from_secs(60);

/// Runs `op` as a task of its own and answers within `limit`. On time out
/// the caller gets an I/O error naming `what`; the operation itself is not
/// cancelled (its state changes happen whole), and ends when the store
/// answers or gives up.
pub async fn bounded<T, F>(limit: Duration, what: &str, op: F) -> Result<T>
where
    T: Send + 'static,
    F: std::future::Future<Output = Result<T>> + Send + 'static,
{
    let task = tokio::spawn(op);
    match tokio::time::timeout(limit, task).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => Err(Error::Backend(format!("{what}: {e}"))),
        Err(_) => Err(Error::Backend(not_answering(what, limit))),
    }
}

/// What a file operation that ran out of time says.
pub fn not_answering(what: &str, limit: Duration) -> String {
    format!(
        "Cua Volume did not answer {what} within {} s: sync with your other computers is stalled or slow",
        limit.as_secs()
    )
}

/// One file or folder's attributes.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Attr {
    pub ino: u64,
    pub is_dir: bool,
    pub size: u64,
    pub mtime_ms: u64,
    pub writable: bool,
}

/// What a rename does when the new name is taken.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RenameMode {
    /// Replaces a file, or an empty folder with a folder.
    #[default]
    Replace,
    /// Fails with EEXIST and changes nothing.
    NoReplace,
}

impl RenameMode {
    /// The mode renameat2(2)'s flags ask for. RENAME_EXCHANGE is refused
    /// with EINVAL, as the call documents for a filesystem without it: the
    /// store changes one name at a time, so a swap could stop halfway.
    pub fn from_flags(flags: u32) -> Result<RenameMode> {
        const RENAME_NOREPLACE: u32 = 1;
        match flags {
            0 => Ok(RenameMode::Replace),
            RENAME_NOREPLACE => Ok(RenameMode::NoReplace),
            _ => Err(Error::Invalid(format!("rename flags {flags:#x}"))),
        }
    }
}

fn exists(key: &str) -> Error {
    Error::Precondition(format!("{key} already exists"))
}

/// Whether two keys name one file on some disks (`Note.md`, `note.md`).
fn same_file(a: &str, b: &str) -> bool {
    let fold = |k: &str| k.split('/').map(fold_component).collect::<Vec<_>>();
    fold(a) == fold(b)
}

/// The operations a mount adapter needs, over a local [`Vfs`] or a remote
/// one (a Space's guest reaching its host through
/// [`crate::remote::RemoteFs`]).
#[async_trait::async_trait]
pub trait FsOps: Send + Sync {
    async fn getattr(&self, ino: u64) -> Result<Attr>;
    async fn lookup(&self, parent: u64, name: &str) -> Result<Attr>;
    async fn readdir(&self, ino: u64) -> Result<Vec<(String, Attr)>>;
    async fn read(&self, ino: u64, offset: u64, len: u64) -> Result<(Vec<u8>, bool)>;
    async fn write(&self, ino: u64, offset: u64, data: &[u8]) -> Result<Attr>;
    async fn create(&self, parent: u64, name: &str) -> Result<Attr>;
    async fn truncate(&self, ino: u64, size: u64) -> Result<Attr>;
    async fn mkdir(&self, parent: u64, name: &str) -> Result<Attr>;
    async fn unlink(&self, parent: u64, name: &str) -> Result<()>;
    async fn rmdir(&self, parent: u64, name: &str) -> Result<()>;
    async fn rename(
        &self,
        from_dir: u64,
        from: &str,
        to_dir: u64,
        to: &str,
        mode: RenameMode,
    ) -> Result<()>;
    /// Uploads the file behind `ino` now (a close or an fsync).
    async fn flush_ino(&self, ino: u64) -> Result<()>;
    /// Uploads everything pending (unmount).
    async fn flush_all(&self) -> Result<()>;
    /// Hands on writes still held on this side for `ino` (a close), and
    /// reports a write that failed after it was acknowledged. Nothing to do
    /// for a local [`Vfs`]; see [`crate::remote::WriteBack`].
    async fn sync_writes(&self, _ino: u64) -> Result<()> {
        Ok(())
    }
}

#[async_trait::async_trait]
impl FsOps for Vfs {
    async fn getattr(&self, ino: u64) -> Result<Attr> {
        Vfs::getattr(self, ino).await
    }
    async fn lookup(&self, parent: u64, name: &str) -> Result<Attr> {
        Vfs::lookup(self, parent, name).await
    }
    async fn readdir(&self, ino: u64) -> Result<Vec<(String, Attr)>> {
        Vfs::readdir(self, ino).await
    }
    async fn read(&self, ino: u64, offset: u64, len: u64) -> Result<(Vec<u8>, bool)> {
        Vfs::read(self, ino, offset, len).await
    }
    async fn write(&self, ino: u64, offset: u64, data: &[u8]) -> Result<Attr> {
        Vfs::write(self, ino, offset, data).await
    }
    async fn create(&self, parent: u64, name: &str) -> Result<Attr> {
        Vfs::create(self, parent, name).await
    }
    async fn truncate(&self, ino: u64, size: u64) -> Result<Attr> {
        Vfs::truncate(self, ino, size).await
    }
    async fn mkdir(&self, parent: u64, name: &str) -> Result<Attr> {
        Vfs::mkdir(self, parent, name).await
    }
    async fn unlink(&self, parent: u64, name: &str) -> Result<()> {
        Vfs::unlink(self, parent, name).await
    }
    async fn rmdir(&self, parent: u64, name: &str) -> Result<()> {
        Vfs::rmdir(self, parent, name).await
    }
    async fn rename(
        &self,
        from_dir: u64,
        from: &str,
        to_dir: u64,
        to: &str,
        mode: RenameMode,
    ) -> Result<()> {
        self.rename_with(from_dir, from, to_dir, to, mode).await
    }
    async fn flush_ino(&self, ino: u64) -> Result<()> {
        let key = self.key_of(ino)?;
        self.flush(&key).await
    }
    async fn flush_all(&self) -> Result<()> {
        Vfs::flush_all(self).await
    }
}

/// The drive error for an errno (the inverse of [`errno`], for errors that
/// crossed a wire).
pub fn error_from_errno(code: i32, msg: String) -> Error {
    match code {
        libc_errno::ENOENT => Error::NotFound(msg),
        libc_errno::EACCES => Error::Forbidden(msg),
        libc_errno::EINVAL | libc_errno::ENOTDIR | libc_errno::EISDIR => Error::Invalid(msg),
        libc_errno::ENOTEMPTY => Error::Precondition(format!("{msg} (not empty)")),
        libc_errno::EEXIST => Error::Precondition(msg),
        libc_errno::EBUSY => Error::LeaseHeld {
            holder: msg,
            expires_ms: 0,
        },
        _ => Error::Backend(msg),
    }
}

/// An errno for a drive error (mount adapters report these).
pub fn errno(e: &Error) -> i32 {
    match e {
        Error::NotFound(_) => libc_errno::ENOENT,
        Error::Forbidden(_) | Error::NotConfirmed(_) => libc_errno::EACCES,
        Error::SecretDetected { .. } => libc_errno::EACCES,
        Error::Invalid(_) => libc_errno::EINVAL,
        Error::Precondition(m) if m.contains("not empty") => libc_errno::ENOTEMPTY,
        Error::Precondition(_) => libc_errno::EEXIST,
        Error::LeaseHeld { .. } => libc_errno::EBUSY,
        Error::Backend(_) => libc_errno::EIO,
    }
}

/// The POSIX numbers (same on macOS and Linux for these).
pub mod libc_errno {
    pub const ENOENT: i32 = 2;
    pub const EIO: i32 = 5;
    pub const EBUSY: i32 = 16;
    pub const EEXIST: i32 = 17;
    pub const ENOTDIR: i32 = 20;
    pub const EISDIR: i32 = 21;
    pub const EINVAL: i32 = 22;
    pub const EACCES: i32 = 13;
    #[cfg(target_os = "linux")]
    pub const ENOTEMPTY: i32 = 39;
    #[cfg(not(target_os = "linux"))]
    pub const ENOTEMPTY: i32 = 66;
}

/// Finder and Spotlight bookkeeping that stays on this machine.
pub fn local_only(name: &str) -> bool {
    name == ".DS_Store"
        || name.starts_with("._")
        || matches!(
            name,
            ".localized"
                | ".hidden"
                | ".metadata_never_index"
                | ".com.apple.timemachine.donotpresent"
        )
}

#[derive(Clone, Debug)]
struct Node {
    /// `a/b.txt` for a file, `a/b/` for a folder, `""` for the root.
    key: String,
    is_dir: bool,
}

#[derive(Clone, Debug)]
struct DirSnap {
    files: BTreeMap<String, ObjectMeta>,
    dirs: BTreeMap<String, ()>,
    writable: HashMap<String, bool>,
    at: Instant,
}

#[derive(Debug)]
struct Dirty {
    spool: PathBuf,
    /// Who wrote it last: it uploads as them, whoever the filesystem acts as
    /// by then.
    by: Context,
    /// The etag the spool was based on (`None`: a new file).
    base_etag: Option<String>,
    /// Bumped by every write; an upload only clears the entry when the
    /// generation it uploaded is still current. A write holds a clone from
    /// before it has the spool's path until its bytes are in.
    generation: Arc<AtomicU64>,
    last_write: Instant,
    /// Who keeps the spool from uploading now: an upload of it, or a rename
    /// or delete of its file. Empty once that is over, also when it was
    /// given up half way (a caller's timeout, an unmount): the spool then
    /// uploads again.
    claim: Weak<()>,
    /// When the last upload failed (until the next write).
    failed_at: Option<Instant>,
    /// Versions of others copied aside for this spool, reported once it is
    /// stored.
    lost: Vec<Conflict>,
    mtime_ms: u64,
}

impl Dirty {
    fn claimed(&self) -> bool {
        self.claim.strong_count() > 0
    }

    /// Whether the spool still is what it was at `generation`, with no write
    /// under way. New writes are kept out by the lock on the entry.
    fn is_still(&mut self, generation: u64) -> bool {
        Arc::get_mut(&mut self.generation).is_some_and(|g| *g.get_mut() == generation)
    }
}

/// Unsaved writes kept from uploading ([`Vfs::hold`]) while it exists.
struct Held {
    generation: u64,
    claim: Arc<()>,
}

/// A write to a spool: until it is dropped, no upload takes the spool for
/// clean.
struct Writing {
    spool: PathBuf,
    generation: Arc<AtomicU64>,
}

impl Writing {
    fn of(d: &Dirty) -> Writing {
        Writing {
            spool: d.spool.clone(),
            generation: d.generation.clone(),
        }
    }

    fn done(self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct Inodes {
    by_key: HashMap<String, u64>,
    by_ino: HashMap<u64, Node>,
    next: u64,
}

/// Counts invalidations, so that what was read from the store before one is
/// not cached after it.
#[derive(Default)]
struct Changes {
    /// Of everything cached.
    all: u64,
    /// Of a folder's listing and the files in it.
    folders: HashMap<String, u64>,
}

/// The filesystem view of a drive for one session.
pub struct Vfs {
    drive: Drive,
    ctx: RwLock<Context>,
    cache: Option<Arc<BlockCache>>,
    streamer: RwLock<Arc<Streamer>>,
    feed: Option<Arc<Feed>>,
    spool_dir: PathBuf,
    local_dir: PathBuf,
    inodes: Mutex<Inodes>,
    dirs: Mutex<HashMap<String, DirSnap>>,
    dir_mtime: Mutex<HashMap<String, u64>>,
    pins: Mutex<HashMap<String, (ObjectMeta, Instant)>>,
    changes: Mutex<Changes>,
    /// The live grants what is cached was read under.
    grants: Mutex<Vec<Grant>>,
    dirty: Mutex<HashMap<String, Dirty>>,
    started_ms: u64,
}

impl std::fmt::Debug for Vfs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vfs").field("ctx", &self.context()).finish()
    }
}

struct Invalidator(std::sync::Weak<Vfs>);

impl ChangeSink for Invalidator {
    fn changed(&self, change: Change) {
        if let Some(v) = self.0.upgrade() {
            match change {
                Change::Put(m) => v.invalidate_key(&m.key),
                Change::Delete(k) => v.invalidate_key(&k),
            }
        }
    }
}

impl RemoteListener for Invalidator {
    fn remote_changed(&self, e: &FeedEntry) {
        if let Some(v) = self.0.upgrade() {
            v.invalidate_key(&e.key);
        }
    }
}

fn parent_key(key: &str) -> &str {
    let k = key.trim_end_matches('/');
    match k.rfind('/') {
        Some(i) => &k[..=i],
        None => "",
    }
}

fn parent_of(key: &str) -> String {
    parent_key(key).to_string()
}

fn name_of(key: &str) -> &str {
    let k = key.trim_end_matches('/');
    match k.rfind('/') {
        Some(i) => &k[i + 1..],
        None => k,
    }
}

fn check_name(name: &str) -> Result<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\']) {
        return Err(Error::Invalid(format!("name {name:?}")));
    }
    if cfg!(windows) {
        check_portable(name)?;
    }
    if is_internal_name(name) {
        return Err(Error::Invalid(format!("{name}: reserved name")));
    }
    Ok(())
}

impl Vfs {
    /// A filesystem over `drive` as `ctx`, spooling under `state`
    /// (`<state>/spool`, `<state>/local`). Registers itself for local and
    /// remote change notices.
    pub fn new(
        drive: &Drive,
        ctx: Context,
        cache: Option<Arc<BlockCache>>,
        feed: Option<Arc<Feed>>,
        state: &Path,
    ) -> Result<Arc<Vfs>> {
        let spool_dir = state.join("spool");
        let local_dir = state.join("local");
        crate::create_private_dir(&spool_dir)?;
        crate::create_private_dir(&local_dir)?;
        // Spools of a previous run that never uploaded are kept aside, not
        // silently dropped.
        if let Ok(rd) = fs::read_dir(&spool_dir) {
            let leftovers: Vec<_> = rd.flatten().collect();
            if !leftovers.is_empty() {
                let keep = state.join(format!("spool-orphaned-{}", now_ms()));
                let _ = fs::rename(&spool_dir, &keep);
                crate::create_private_dir(&spool_dir)?;
            }
        }
        let backend = drive.backend();
        let streamer = Arc::new(Streamer::new(backend.clone(), cache.clone()));
        let mut inodes = Inodes {
            next: ROOT + 1,
            ..Default::default()
        };
        inodes.by_key.insert(String::new(), ROOT);
        inodes.by_ino.insert(
            ROOT,
            Node {
                key: String::new(),
                is_dir: true,
            },
        );
        let vfs = Arc::new(Vfs {
            drive: drive.clone(),
            ctx: RwLock::new(ctx),
            cache,
            streamer: RwLock::new(streamer),
            feed: feed.clone(),
            spool_dir,
            local_dir,
            inodes: Mutex::new(inodes),
            dirs: Mutex::new(HashMap::new()),
            dir_mtime: Mutex::new(HashMap::new()),
            pins: Mutex::new(HashMap::new()),
            changes: Mutex::default(),
            grants: Mutex::default(),
            dirty: Mutex::new(HashMap::new()),
            started_ms: now_ms(),
        });
        let inv = Arc::new(Invalidator(Arc::downgrade(&vfs)));
        drive.add_sink(inv.clone());
        if let Some(f) = &feed {
            f.add_listener(inv);
        }
        Ok(vfs)
    }

    fn session(&self) -> Session {
        self.drive.session(self.context())
    }

    /// Who this filesystem acts as.
    pub fn context(&self) -> Context {
        self.ctx.read().unwrap().clone()
    }

    /// Acts as `ctx` from now on, without remounting: a Space's volume
    /// becomes its agent's view while a persistent agent runs there, and
    /// the Space's own view again after. Writes still spooled land first;
    /// one that can't (refused by the secret scanner, the store away) stays
    /// spooled and uploads later as the principal that made it, and never
    /// keeps the old view open. Directory listings are read again.
    pub async fn set_context(&self, ctx: Context) -> Result<()> {
        if self.context() == ctx {
            return Ok(());
        }
        match tokio::time::timeout(LAND_BEFORE_SWITCH, self.flush_all()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "a write did not land before the view changed")
            }
            Err(_) => tracing::warn!("writes were still uploading when the view changed"),
        }
        *self.ctx.write().unwrap() = ctx;
        self.forget_all();
        Ok(())
    }

    /// Drops every cached listing and pinned version, and makes every folder
    /// read as changed, so the guest's kernel lists it again.
    fn forget_all(&self) {
        self.forget_cached();
        let now = now_ms();
        let mut m = self.dir_mtime.lock().unwrap();
        for v in m.values_mut() {
            *v = now;
        }
        m.insert(String::new(), now);
    }

    fn forget_cached(&self) {
        // Counted first: a reader checks the count under the lock of what it
        // adds to.
        self.changes.lock().unwrap().all += 1;
        self.dirs.lock().unwrap().clear();
        self.pins.lock().unwrap().clear();
    }

    /// Where the invalidations of `folder` stand.
    fn stamp(&self, folder: &str) -> (u64, u64) {
        let c = self.changes.lock().unwrap();
        (c.all, c.folders.get(folder).copied().unwrap_or(0))
    }

    /// Forgets what was cached under other grants: an access that was
    /// revoked, or ran out, ends at once, and a new one shows.
    fn follow_grants(&self) {
        if self.context().principal == crate::Principal::User {
            return;
        }
        let live = self.drive.live_grants();
        let mut seen = self.grants.lock().unwrap();
        if *seen != live {
            *seen = live;
            self.forget_all();
        }
    }

    /// Whether the principal this filesystem acts as has `want` on `key`:
    /// unsaved writes may be another's, or older than a revoked grant.
    fn may(&self, key: &str, want: Mode) -> bool {
        let session = self.session();
        session.context().principal == crate::Principal::User
            || matches!(session.mode(key), Ok(Some(m)) if m.allows(want))
    }

    /// Refuses a file kept on this machine only (`key`) once the principal
    /// this filesystem acts as cannot see its folder: an inode from another's
    /// view, or from before a grant was revoked, still names it.
    fn check_local(&self, key: &str) -> Result<()> {
        if self.session().sees_folder(&parent_of(key)) {
            return Ok(());
        }
        Err(Error::Forbidden(format!("{key} is not visible here")))
    }

    /// The streamer for the drive's current backend (rebuilt after a
    /// storage switch, and after new keys for the same bucket: the old ones
    /// may be revoked).
    pub fn streamer(&self) -> Arc<Streamer> {
        let backend = self.drive.backend();
        {
            let s = self.streamer.read().unwrap();
            if Arc::ptr_eq(s.backend(), &backend) {
                return s.clone();
            }
        }
        let st = Arc::new(Streamer::new(backend, self.cache.clone()));
        *self.streamer.write().unwrap() = st.clone();
        self.forget_cached();
        st
    }

    fn invalidate_key(&self, key: &str) {
        let parent = parent_of(key);
        let now = now_ms();
        {
            let mut c = self.changes.lock().unwrap();
            let mut p = parent.clone();
            loop {
                *c.folders.entry(p.clone()).or_default() += 1;
                if p.is_empty() {
                    break;
                }
                p = parent_of(&p);
            }
        }
        {
            let mut dirs = self.dirs.lock().unwrap();
            dirs.remove(&parent);
            // A new folder marker (or a first file in a new folder) changes
            // every ancestor's listing too.
            let mut p = parent.clone();
            while !p.is_empty() {
                p = parent_of(&p);
                dirs.remove(&p);
            }
        }
        {
            let mut m = self.dir_mtime.lock().unwrap();
            let mut p = parent;
            loop {
                m.insert(p.clone(), now);
                if p.is_empty() {
                    break;
                }
                p = parent_of(&p);
            }
        }
        // The next read pins what the store reports then, not the version
        // id a write answered with: a store without versioning (Cloudflare
        // R2) answers a write with an id and then refuses to read by it.
        self.pins.lock().unwrap().remove(key);
    }

    fn ino_for(&self, key: &str, is_dir: bool) -> u64 {
        let mut ix = self.inodes.lock().unwrap();
        if let Some(i) = ix.by_key.get(key) {
            return *i;
        }
        let ino = ix.next;
        ix.next += 1;
        ix.by_key.insert(key.to_string(), ino);
        ix.by_ino.insert(
            ino,
            Node {
                key: key.to_string(),
                is_dir,
            },
        );
        ino
    }

    /// Numbers inodes from here on above `floor` (never lower than they
    /// already are). The macOS mount's server keeps its file handle
    /// generation across daemon restarts, so a restarted daemon can serve
    /// the mount it left behind: its inodes must then never reuse a number
    /// the previous daemon handed out for another file, or the kernel's
    /// cached handles would reach the wrong file. See
    /// [`crate::nfs::ino_floor`].
    pub fn start_inos_above(&self, floor: u64) {
        let mut ix = self.inodes.lock().unwrap();
        ix.next = ix.next.max(floor);
    }

    /// Whether `ino` is an inode this view handed out.
    pub fn knows(&self, ino: u64) -> bool {
        self.inodes.lock().unwrap().by_ino.contains_key(&ino)
    }

    fn node(&self, ino: u64) -> Result<Node> {
        self.inodes
            .lock()
            .unwrap()
            .by_ino
            .get(&ino)
            .cloned()
            .ok_or_else(|| Error::NotFound(format!("inode {ino}")))
    }

    fn dir_node(&self, ino: u64) -> Result<Node> {
        let n = self.node(ino)?;
        if !n.is_dir {
            return Err(Error::Invalid(format!("{} is not a folder", n.key)));
        }
        Ok(n)
    }

    /// The key an inode names now.
    pub fn key_of(&self, ino: u64) -> Result<String> {
        Ok(self.node(ino)?.key)
    }

    fn local_path(&self, key: &str) -> PathBuf {
        let mut p = self.local_dir.clone();
        for c in key.split('/').filter(|c| !c.is_empty()) {
            p.push(c);
        }
        p
    }

    async fn snapshot(&self, folder: &str) -> Result<DirSnap> {
        // Touch the streamer so a backend switch clears stale listings.
        let _ = self.streamer();
        self.follow_grants();
        if let Some(s) = self.dirs.lock().unwrap().get(folder)
            && s.at.elapsed() < DIR_TTL
        {
            return Ok(s.clone());
        }
        let stamp = self.stamp(folder);
        let entries = self.session().ls(folder).await?;
        let mut snap = DirSnap {
            files: BTreeMap::new(),
            dirs: BTreeMap::new(),
            writable: HashMap::new(),
            at: Instant::now(),
        };
        for e in entries {
            snap.writable
                .insert(e.name.clone(), e.mode == Mode::ReadWrite);
            if e.folder {
                snap.dirs.insert(e.name, ());
            } else {
                snap.files.insert(
                    e.name.clone(),
                    ObjectMeta {
                        key: e.path,
                        size: e.size,
                        etag: e.etag,
                        version: String::new(),
                        modified_ms: e.modified_ms,
                    },
                );
            }
        }
        let mut dirs = self.dirs.lock().unwrap();
        if self.stamp(folder) == stamp {
            dirs.insert(folder.to_string(), snap.clone());
        }
        drop(dirs);
        Ok(snap)
    }

    fn dir_attr(&self, ino: u64, key: &str, writable: bool) -> Attr {
        Attr {
            ino,
            is_dir: true,
            size: 0,
            mtime_ms: self
                .dir_mtime
                .lock()
                .unwrap()
                .get(key)
                .copied()
                .unwrap_or(self.started_ms),
            writable,
        }
    }

    /// Size and time of `key`'s unsaved writes, if there are any to see.
    fn dirty_attr(&self, key: &str) -> Option<(u64, u64)> {
        let (spool, mtime_ms) = {
            let d = self.dirty.lock().unwrap();
            let x = d.get(key)?;
            (x.spool.clone(), x.mtime_ms)
        };
        if !self.may(key, Mode::Read) {
            return None;
        }
        match fs::metadata(&spool) {
            Ok(m) => Some((m.len(), mtime_ms)),
            Err(_) => {
                let d = self.dirty.lock().unwrap();
                let x = d.get(key)?;
                let size = fs::metadata(&x.spool).map(|m| m.len()).unwrap_or(0);
                Some((size, x.mtime_ms))
            }
        }
    }

    /// Attributes of an inode.
    pub async fn getattr(&self, ino: u64) -> Result<Attr> {
        let n = self.node(ino)?;
        if n.key.is_empty() {
            return Ok(self.dir_attr(ino, "", self.context().principal == crate::Principal::User));
        }
        self.attr_of(&n.key, n.is_dir).await
    }

    async fn attr_of(&self, key: &str, is_dir: bool) -> Result<Attr> {
        let parent = parent_of(key);
        let name = name_of(key).to_string();
        if !is_dir {
            if let Some((size, mtime)) = self.dirty_attr(key) {
                return Ok(Attr {
                    ino: self.ino_for(key, false),
                    is_dir: false,
                    size,
                    mtime_ms: mtime,
                    writable: true,
                });
            }
            if local_only(&name) {
                self.check_local(key)?;
                let m = fs::metadata(self.local_path(key))
                    .map_err(|_| Error::NotFound(key.to_string()))?;
                return Ok(Attr {
                    ino: self.ino_for(key, false),
                    is_dir: false,
                    size: m.len(),
                    mtime_ms: mtime_ms(&m),
                    writable: true,
                });
            }
        }
        let snap = self.snapshot(&parent).await?;
        let writable = snap.writable.get(&name).copied().unwrap_or(false);
        if is_dir {
            if snap.dirs.contains_key(&name) {
                return Ok(self.dir_attr(self.ino_for(key, true), key, writable));
            }
        } else if let Some(m) = snap.files.get(&name) {
            return Ok(Attr {
                ino: self.ino_for(key, false),
                is_dir: false,
                size: m.size,
                mtime_ms: m.modified_ms,
                writable,
            });
        }
        Err(Error::NotFound(key.to_string()))
    }

    /// The child `name` of folder `parent`.
    pub async fn lookup(&self, parent: u64, name: &str) -> Result<Attr> {
        let p = self.dir_node(parent)?;
        if check_name(name).is_err() {
            return Err(Error::NotFound(name.to_string()));
        }
        let file_key = format!("{}{name}", p.key);
        if self.dirty.lock().unwrap().contains_key(&file_key) {
            return self.attr_of(&file_key, false).await;
        }
        if local_only(name) {
            return self.attr_of(&file_key, false).await;
        }
        let snap = self.snapshot(&p.key).await?;
        if snap.files.contains_key(name) {
            return self.attr_of(&file_key, false).await;
        }
        if snap.dirs.contains_key(name) {
            return self.attr_of(&format!("{file_key}/"), true).await;
        }
        Err(Error::NotFound(file_key))
    }

    /// Walks from the root to `key` (`a/b/` for a folder, `a/b` for a
    /// file).
    pub async fn lookup_path(&self, key: &str) -> Result<Attr> {
        let mut attr = self.getattr(ROOT).await?;
        for c in key.split('/').filter(|c| !c.is_empty()) {
            attr = self.lookup(attr.ino, c).await?;
        }
        Ok(attr)
    }

    /// A folder's children, sorted by name (deterministic for paging).
    pub async fn readdir(&self, ino: u64) -> Result<Vec<(String, Attr)>> {
        let p = self.dir_node(ino)?;
        let snap = self.snapshot(&p.key).await?;
        let mut out: BTreeMap<String, Attr> = BTreeMap::new();
        for name in snap.dirs.keys() {
            let key = format!("{}{name}/", p.key);
            let w = snap.writable.get(name).copied().unwrap_or(false);
            out.insert(
                name.clone(),
                self.dir_attr(self.ino_for(&key, true), &key, w),
            );
        }
        for (name, m) in &snap.files {
            let key = format!("{}{name}", p.key);
            let (size, mtime) = self.dirty_attr(&key).unwrap_or((m.size, m.modified_ms));
            out.insert(
                name.clone(),
                Attr {
                    ino: self.ino_for(&key, false),
                    is_dir: false,
                    size,
                    mtime_ms: mtime,
                    writable: snap.writable.get(name).copied().unwrap_or(false),
                },
            );
        }
        // Files written here and not uploaded yet.
        let pending: Vec<String> = self
            .dirty
            .lock()
            .unwrap()
            .keys()
            .filter(|k| parent_key(k) == p.key)
            .cloned()
            .collect();
        for key in pending {
            let name = name_of(&key).to_string();
            if !out.contains_key(&name)
                && let Some((size, mtime)) = self.dirty_attr(&key)
            {
                out.insert(
                    name,
                    Attr {
                        ino: self.ino_for(&key, false),
                        is_dir: false,
                        size,
                        mtime_ms: mtime,
                        writable: true,
                    },
                );
            }
        }
        // Finder metadata kept here.
        if let Ok(rd) = fs::read_dir(self.local_path(&p.key)) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if local_only(&name)
                    && let Ok(m) = e.metadata()
                    && m.is_file()
                {
                    let key = format!("{}{name}", p.key);
                    out.insert(
                        name,
                        Attr {
                            ino: self.ino_for(&key, false),
                            is_dir: false,
                            size: m.len(),
                            mtime_ms: mtime_ms(&m),
                            writable: true,
                        },
                    );
                }
            }
        }
        Ok(out.into_iter().collect())
    }

    async fn pin(&self, key: &str) -> Result<ObjectMeta> {
        self.follow_grants();
        if let Some((m, at)) = self.pins.lock().unwrap().get(key)
            && at.elapsed() < PIN_TTL
        {
            return Ok(m.clone());
        }
        let parent = parent_of(key);
        let stamp = self.stamp(&parent);
        let m = self.session().open(key, None).await?;
        let mut pins = self.pins.lock().unwrap();
        if self.stamp(&parent) == stamp {
            pins.insert(key.to_string(), (m.clone(), Instant::now()));
        }
        drop(pins);
        Ok(m)
    }

    /// Reads `len` bytes at `offset`; returns the bytes and whether the
    /// read reached the end of the file.
    pub async fn read(&self, ino: u64, offset: u64, len: u64) -> Result<(Vec<u8>, bool)> {
        let n = self.node(ino)?;
        if n.is_dir {
            return Err(Error::Invalid(format!("{} is a folder", n.key)));
        }
        // Opened under the lock: an upload that ends removes the spool.
        let spool = match self.dirty.lock().unwrap().get(&n.key) {
            Some(_) if !self.may(&n.key, Mode::Read) => {
                return Err(Error::Forbidden(format!("{} is not readable here", n.key)));
            }
            Some(d) => Some(File::open(&d.spool)?),
            None if local_only(name_of(&n.key)) => {
                self.check_local(&n.key)?;
                Some(File::open(self.local_path(&n.key))?)
            }
            None => None,
        };
        if let Some(file) = spool {
            return tokio::task::spawn_blocking(move || read_file_range(&file, offset, len))
                .await
                .map_err(|e| Error::Backend(e.to_string()))?;
        }
        let m = self.pin(&n.key).await?;
        let bytes = self
            .streamer()
            .read(&n.key, &m.version, m.size, offset, len)
            .await?;
        let eof = offset.saturating_add(bytes.len() as u64) >= m.size;
        Ok((bytes, eof))
    }

    /// The spool of `key`, for one write: made when there is none, with the
    /// current content copied in unless `truncate` (the caller replaces it
    /// anyway).
    async fn ensure_dirty(&self, key: &str, truncate: bool) -> Result<Writing> {
        // The drive would store it as another file.
        path::check_exact(key)?;
        let session = self.session();
        session
            .mode(key)?
            .filter(|m| *m == Mode::ReadWrite)
            .ok_or_else(|| Error::Forbidden(format!("{key} is read-only here")))?;
        if let Some(d) = self.dirty.lock().unwrap().get_mut(key) {
            if truncate {
                File::create(&d.spool)?;
            }
            d.by = session.context().clone();
            return Ok(Writing::of(d));
        }
        let name = name_of(key).to_string();
        check_name(&name)?;
        let spool = Temp(self.spool_dir.join(crate::new_id()));
        let mut base = session.drive().backend().head(key).await?;
        {
            let mut f = File::create(&spool.0)?;
            if base.is_some() && !truncate {
                // Copy the current content in, a chunk at a time.
                let meta = session.open(key, None).await?;
                let st = self.streamer();
                let mut off = 0;
                while off < meta.size {
                    let chunk = st.read(key, &meta.version, meta.size, off, 8 << 20).await?;
                    if chunk.is_empty() {
                        // Going on would save the file without its end.
                        return Err(Error::Backend(format!(
                            "{key}: only {off} of {} bytes could be read",
                            meta.size
                        )));
                    }
                    f.write_all(&chunk)?;
                    off += chunk.len() as u64;
                }
                base = Some(meta);
            }
        }
        let mut d = self.dirty.lock().unwrap();
        // Another writer may have raced us; keep theirs.
        if let Some(d) = d.get_mut(key) {
            if truncate {
                File::create(&d.spool)?;
            }
            d.by = session.context().clone();
            return Ok(Writing::of(d));
        }
        let made = Dirty {
            spool: spool.keep(),
            by: session.context().clone(),
            base_etag: base.map(|m| m.etag),
            generation: Arc::default(),
            last_write: Instant::now(),
            claim: Weak::new(),
            failed_at: None,
            lost: vec![],
            mtime_ms: now_ms(),
        };
        let writing = Writing::of(&made);
        d.insert(key.to_string(), made);
        Ok(writing)
    }

    fn touch_dirty(&self, key: &str) {
        let size = {
            let mut d = self.dirty.lock().unwrap();
            let Some(x) = d.get_mut(key) else { return };
            x.last_write = Instant::now();
            x.mtime_ms = now_ms();
            x.failed_at = None;
            fs::metadata(&x.spool).map(|m| m.len()).unwrap_or(0)
        };
        if let Some(f) = &self.feed {
            f.set_pending(key, Some(size));
        }
        let mut m = self.dir_mtime.lock().unwrap();
        m.insert(parent_of(key), now_ms());
    }

    /// Creates an empty file (or truncates an existing one).
    pub async fn create(&self, parent: u64, name: &str) -> Result<Attr> {
        let p = self.dir_node(parent)?;
        check_name(name)?;
        let key = format!("{}{name}", p.key);
        if local_only(name) {
            self.check_local(&key)?;
            let path = self.local_path(&key);
            if let Some(d) = path.parent() {
                fs::create_dir_all(d)?;
            }
            File::create(&path)?;
            return self.attr_of(&key, false).await;
        }
        if self.snapshot(&p.key).await?.dirs.contains_key(name) {
            return Err(Error::Invalid(format!("{key} is a folder")));
        }
        // Refused here, not at the upload, when the caller has gone.
        self.session().check_new_name(&key).await?;
        let writing = self.ensure_dirty(&key, true).await?;
        self.touch_dirty(&key);
        writing.done();
        self.attr_of(&key, false).await
    }

    /// Writes `data` at `offset`.
    pub async fn write(&self, ino: u64, offset: u64, data: &[u8]) -> Result<Attr> {
        let n = self.node(ino)?;
        if n.is_dir {
            return Err(Error::Invalid(format!("{} is a folder", n.key)));
        }
        check_size(offset.checked_add(data.len() as u64))?;
        let (path, writing) = if local_only(name_of(&n.key)) {
            self.check_local(&n.key)?;
            let p = self.local_path(&n.key);
            if let Some(d) = p.parent() {
                fs::create_dir_all(d)?;
            }
            (p, None)
        } else {
            let w = self.ensure_dirty(&n.key, false).await?;
            (w.spool.clone(), Some(w))
        };
        let data = data.to_vec();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let f = OpenOptions::new()
                .create(writing.is_none())
                .truncate(false)
                .write(true)
                .open(&path)?;
            let written = write_at(&f, &data, offset);
            // Here, not in the caller, who may have given up on it. What a
            // failed write did put in the file counts too.
            if let Some(w) = writing {
                w.done();
            }
            Ok(written?)
        })
        .await
        .map_err(|e| Error::Backend(e.to_string()))??;
        self.written(ino).await
    }

    /// After a write to `ino`, under the name it has by now.
    async fn written(&self, ino: u64) -> Result<Attr> {
        self.touch_dirty(&self.key_of(ino)?);
        self.getattr(ino).await
    }

    /// Sets the size (truncate or extend with zeros).
    pub async fn truncate(&self, ino: u64, size: u64) -> Result<Attr> {
        let n = self.node(ino)?;
        if n.is_dir {
            return Err(Error::Invalid(format!("{} is a folder", n.key)));
        }
        check_size(Some(size))?;
        let (path, writing) = if local_only(name_of(&n.key)) {
            self.check_local(&n.key)?;
            (self.local_path(&n.key), None)
        } else {
            let w = self.ensure_dirty(&n.key, size == 0).await?;
            (w.spool.clone(), Some(w))
        };
        OpenOptions::new().write(true).open(&path)?.set_len(size)?;
        if let Some(w) = writing {
            w.done();
        }
        self.written(ino).await
    }

    /// Makes a folder. Fails when the name is taken: a program that makes a
    /// folder for a lock counts on it.
    pub async fn mkdir(&self, parent: u64, name: &str) -> Result<Attr> {
        let p = self.dir_node(parent)?;
        check_name(name)?;
        if local_only(name) {
            return Err(Error::Forbidden(format!("{name}: not stored in the drive")));
        }
        let key = format!("{}{name}/", p.key);
        path::check_exact(&key)?;
        match self.lookup(parent, name).await {
            Ok(_) => return Err(exists(&key)),
            Err(Error::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
        self.session().mkdir_new(&key).await?;
        self.attr_of(&key, true).await
    }

    /// Waits (bounded) until `key` has no upload in flight, so a rename or
    /// delete never races an upload that would bring the old name back.
    async fn settle(&self, key: &str) {
        for _ in 0..3000 {
            if !self
                .dirty
                .lock()
                .unwrap()
                .get(key)
                .is_some_and(Dirty::claimed)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Removes a file.
    pub async fn unlink(&self, parent: u64, name: &str) -> Result<()> {
        let p = self.dir_node(parent)?;
        check_name(name)?;
        let key = format!("{}{name}", p.key);
        if local_only(name) {
            self.check_local(&key)?;
            fs::remove_file(self.local_path(&key))?;
            return Ok(());
        }
        path::check_exact(&key)?;
        self.settle(&key).await;
        // What was not uploaded yet is held back now, and dropped once the
        // file is gone.
        let held = self.hold(&key)?;
        let deleted = match self.session().delete(&key, Condition::None).await {
            // Only ever existed here.
            Err(Error::NotFound(_)) if held.is_some() => {
                self.invalidate_key(&key);
                Ok(())
            }
            r => r,
        };
        if let Some(held) = held {
            self.release(&key, held, deleted.is_ok());
        }
        deleted
    }

    /// Keeps `key`'s unsaved writes, if there are any, from uploading until
    /// [`Vfs::release`], or until what is returned is dropped.
    fn hold(&self, key: &str) -> Result<Option<Held>> {
        match self.dirty.lock().unwrap().get_mut(key) {
            Some(x) if x.claimed() => Err(Error::Backend(format!("{key} is still uploading"))),
            Some(x) => {
                let claim = Arc::new(());
                x.claim = Arc::downgrade(&claim);
                Ok(Some(Held {
                    generation: x.generation.load(Ordering::SeqCst),
                    claim,
                }))
            }
            None => Ok(None),
        }
    }

    /// Lets go of what [`Vfs::hold`] held: dropped with the file it was for
    /// (`gone`), or left to upload. What was written since then is a file made
    /// again under that name, and stays.
    fn release(&self, key: &str, held: Held, gone: bool) {
        let Held { generation, claim } = held;
        let mut d = self.dirty.lock().unwrap();
        drop(claim);
        let Some(x) = d.get_mut(key) else { return };
        if !gone || !x.is_still(generation) {
            return;
        }
        if let Some(x) = d.remove(key) {
            let _ = fs::remove_file(x.spool);
        }
        drop(d);
        if let Some(f) = &self.feed {
            f.set_pending(key, None);
        }
    }

    /// Removes an empty folder.
    pub async fn rmdir(&self, parent: u64, name: &str) -> Result<()> {
        let p = self.dir_node(parent)?;
        check_name(name)?;
        let key = format!("{}{name}/", p.key);
        path::check_exact(&key)?;
        let has_pending = self
            .dirty
            .lock()
            .unwrap()
            .keys()
            .any(|k| k.starts_with(&key));
        if has_pending {
            return Err(Error::Precondition(format!("{key} is not empty")));
        }
        self.session().rmdir(&key).await?;
        self.invalidate_key(&key);
        Ok(())
    }

    /// [`Vfs::rename_with`], replacing what is at the new name.
    pub async fn rename(&self, from_dir: u64, from: &str, to_dir: u64, to: &str) -> Result<()> {
        self.rename_with(from_dir, from, to_dir, to, RenameMode::Replace)
            .await
    }

    /// Renames a file or folder (a copy and a delete in the store; a
    /// folder moves every file under it). What it replaces is never removed
    /// first, so a rename that fails leaves both names as they were.
    pub async fn rename_with(
        &self,
        from_dir: u64,
        from: &str,
        to_dir: u64,
        to: &str,
        mode: RenameMode,
    ) -> Result<()> {
        let fp = self.dir_node(from_dir)?;
        let tp = self.dir_node(to_dir)?;
        check_name(from)?;
        check_name(to)?;
        let src = format!("{}{from}", fp.key);
        let dst = format!("{}{to}", tp.key);
        for (name, key) in [(from, &src), (to, &dst)] {
            if local_only(name) {
                self.check_local(key)?;
            }
        }
        if local_only(from) && !local_only(to) {
            return self.rename_out_of_local(&src, &dst, mode).await;
        }
        if local_only(from) || local_only(to) {
            let (a, b) = (self.local_path(&src), self.local_path(&dst));
            if let Some(d) = b.parent() {
                fs::create_dir_all(d)?;
            }
            match mode {
                RenameMode::Replace => fs::rename(a, b)?,
                // Unlike a rename, a link never replaces.
                RenameMode::NoReplace => {
                    fs::hard_link(&a, b).map_err(|e| match e.kind() {
                        std::io::ErrorKind::AlreadyExists => exists(&dst),
                        _ => e.into(),
                    })?;
                    fs::remove_file(a)?;
                }
            }
            self.move_inodes(&src, &dst);
            return Ok(());
        }
        if src == dst {
            return match mode {
                RenameMode::Replace => Ok(()),
                RenameMode::NoReplace => Err(exists(&dst)),
            };
        }
        if is_internal(&src) || is_internal(&dst) {
            return Err(Error::Invalid(format!("{src} -> {dst}: reserved name")));
        }
        let from_folder = format!("{src}/");
        if dst.starts_with(&from_folder) {
            return Err(Error::Invalid(format!("{dst} is inside {src}")));
        }
        // Before anything changes, here or in the store.
        let session = self.session();
        session.require_write_all([src.as_str(), dst.as_str()], "move")?;
        session.check_new_name(&dst).await?;
        self.settle(&src).await;
        self.settle(&dst).await;
        let backend = session.drive().backend();
        let is_file =
            self.dirty.lock().unwrap().contains_key(&src) || backend.head(&src).await?.is_some();
        if is_file {
            path::check_exact(&src)?;
            path::check_exact(&dst)?;
            let replaces = self.check_target(&src, &dst, true, mode).await?;
            if !self.rename_spooled(&src, &dst, mode).await? {
                self.rename_stored(&session, &src, &dst, mode, replaces)
                    .await?;
            }
        } else {
            path::check_exact(&from_folder)?;
            path::check_exact(&format!("{dst}/"))?;
            let moves = self.folder_moves(&session, &src, &dst).await?;
            self.check_target(&src, &dst, false, mode).await?;
            let moved = self.move_folder(&session, &src, &dst, &moves, mode).await;
            self.invalidate_key(&from_folder);
            self.invalidate_key(&format!("{dst}/"));
            moved?;
        }
        self.move_inodes(&src, &dst);
        Ok(())
    }

    /// Stores a file kept on this machine only under a name the drive holds:
    /// a tool that writes a temporary file and renames it (`rsync` writes
    /// `__init__.py` as `.__init__.py.XXXXXX`) makes a real one that way.
    /// The local file goes once the new one is stored.
    async fn rename_out_of_local(&self, src: &str, dst: &str, mode: RenameMode) -> Result<()> {
        let local = self.local_path(src);
        if !fs::metadata(&local).is_ok_and(|m| m.is_file()) {
            return Err(Error::NotFound(src.to_string()));
        }
        if is_internal(dst) {
            return Err(Error::Invalid(format!("{src} -> {dst}: reserved name")));
        }
        path::check_exact(dst)?;
        let session = self.session();
        session.require_write_all([dst], "move")?;
        session.check_new_name(dst).await?;
        self.settle(dst).await;
        self.check_target(src, dst, true, mode).await?;
        // Unsaved writes to the file it replaces go with that file.
        let held = self.hold(dst)?;
        let cond = match mode {
            RenameMode::Replace => Condition::None,
            RenameMode::NoReplace => Condition::IfNoneMatch,
        };
        let stored = session.write_file(dst, &local, cond).await;
        if let Some(held) = held {
            self.release(dst, held, stored.is_ok());
        }
        let meta = stored?;
        fs::remove_file(&local)?;
        if let Some(f) = &self.feed {
            f.event("upload_done", dst, "", meta.size, &meta.version, "");
        }
        self.invalidate_key(dst);
        self.move_inodes(src, dst);
        Ok(())
    }

    /// Keeps inode numbers over a rename: the moved node (and its children)
    /// now name the new keys. The number of a file it replaced names nothing
    /// from here on: through it, a program that still has that file open
    /// would write into the new one.
    fn move_inodes(&self, src: &str, dst: &str) {
        let mut ix = self.inodes.lock().unwrap();
        let moves: Vec<(String, u64)> = ix
            .by_key
            .iter()
            .filter(|(k, _)| *k == src || k.starts_with(&format!("{src}/")))
            .map(|(k, i)| (k.clone(), *i))
            .collect();
        for (old, ino) in moves {
            let new = format!("{dst}{}", &old[src.len()..]);
            ix.by_key.remove(&old);
            if let Some(replaced) = ix.by_key.insert(new.clone(), ino) {
                ix.by_ino.remove(&replaced);
            }
            if let Some(n) = ix.by_ino.get_mut(&ino) {
                n.key = new;
            }
        }
    }

    /// Every object a rename of folder `src` moves, with its new key.
    async fn folder_moves(
        &self,
        session: &Session,
        src: &str,
        dst: &str,
    ) -> Result<Vec<(ObjectMeta, String)>> {
        let folder = format!("{src}/");
        // Files written here and not uploaded yet move with the rest.
        let unsaved: Vec<String> = {
            let d = self.dirty.lock().unwrap();
            d.keys()
                .filter(|k| k.starts_with(&folder))
                .cloned()
                .collect()
        };
        for key in unsaved {
            self.flush(&key).await?;
        }
        let objects = session.drive().backend().list(&folder).await?;
        let moves: Vec<(ObjectMeta, String)> = objects
            .into_iter()
            .map(|m| {
                let mut target = format!("{dst}/{}", path::below(&m.key, &folder));
                if is_placeholder(&m.key) {
                    target.push_str(FOLDER_MARKER);
                }
                (m, target)
            })
            .collect();
        if moves.is_empty() {
            return Err(Error::NotFound(src.to_string()));
        }
        // Before anything moves: a read-only folder inside, on either
        // side, or one of the drive's own files keeps it all in place.
        session.require_write_all(
            moves.iter().flat_map(|(a, b)| [a.key.as_str(), b.as_str()]),
            "move",
        )?;
        if let Some(key) = moves
            .iter()
            .map(|(m, _)| &m.key)
            .find(|key| is_internal(key.strip_suffix(FOLDER_MARKER).unwrap_or(key)))
        {
            return Err(Error::Invalid(format!("{key}: reserved name")));
        }
        for (m, target) in &moves {
            path::check_exact(&m.key)?;
            path::check_exact(target)?;
        }
        Ok(moves)
    }

    /// Refuses a rename onto something it may not replace. Returns whether
    /// a file is there to replace.
    async fn check_target(
        &self,
        src: &str,
        dst: &str,
        is_file: bool,
        mode: RenameMode,
    ) -> Result<bool> {
        let backend = self.drive.backend();
        let folder = format!("{dst}/");
        let (unsaved_file, unsaved_inside) = {
            let d = self.dirty.lock().unwrap();
            (
                d.contains_key(dst),
                d.keys().any(|k| k.starts_with(&folder)),
            )
        };
        // A disk that ignores case answers with the source itself.
        let stored = backend.head(dst).await?.is_some_and(|m| m.key != src);
        let inside: Vec<String> = if same_file(src, dst) {
            let from_folder = format!("{src}/");
            let objects = backend.list(&folder).await?;
            objects
                .into_iter()
                .map(|m| m.key)
                .filter(|k| !k.starts_with(&from_folder))
                .collect()
        } else {
            let (files, folders) = backend.list_dir(&folder).await?;
            files.into_iter().map(|m| m.key).chain(folders).collect()
        };
        let file = unsaved_file || stored;
        let is_folder = unsaved_inside || !inside.is_empty();
        if mode == RenameMode::NoReplace && (file || is_folder) {
            return Err(exists(dst));
        }
        if is_file && is_folder {
            return Err(Error::Precondition(format!("{dst} is a folder")));
        }
        if !is_file {
            if file {
                return Err(Error::Precondition(format!("{dst} is a file")));
            }
            let marker = format!("{folder}{FOLDER_MARKER}");
            if unsaved_inside || inside.iter().any(|k| *k != marker && *k != folder) {
                return Err(Error::Precondition(format!("{folder} is not empty")));
            }
        }
        Ok(file)
    }

    /// Renames a file that is in the store and has no unsaved writes.
    async fn rename_stored(
        &self,
        session: &Session,
        src: &str,
        dst: &str,
        mode: RenameMode,
        replaces: bool,
    ) -> Result<()> {
        // Unsaved writes to the file being replaced must not upload over
        // the new one: held back now, and dropped once it is there.
        if mode == RenameMode::NoReplace && self.dirty.lock().unwrap().contains_key(dst) {
            return Err(exists(dst));
        }
        let there = session.drive().backend().head(src).await?;
        let there = there.ok_or_else(|| Error::NotFound(src.to_string()))?;
        let held = self.hold(dst)?;
        let moves = [(there, dst.to_string())];
        let moved = self
            .move_objects(session, &moves, mode, replaces, None)
            .await;
        if let Some(held) = held {
            self.release(dst, held, moved.is_ok());
        }
        self.invalidate_key(src);
        self.invalidate_key(dst);
        moved
    }

    /// Moves folder `src`'s objects (`moves`) to `dst`.
    async fn move_folder(
        &self,
        session: &Session,
        src: &str,
        dst: &str,
        moves: &[(ObjectMeta, String)],
        mode: RenameMode,
    ) -> Result<()> {
        let claim = match mode {
            RenameMode::Replace => None,
            RenameMode::NoReplace => self.claim_target(session, src, dst).await?,
        };
        self.move_objects(session, moves, mode, false, claim).await
    }

    /// Takes the free name `dst` for folder `src`: the store lets one rename
    /// create the folder's marker, so of several to one name the others fail
    /// here, before they copy anything into it. The marker stays once the
    /// files are there, for a rename that looked before they were. Returns
    /// it and what it is deleted with; `None` when `dst` is `src` itself in
    /// another case, whose own marker is there already.
    async fn claim_target(
        &self,
        session: &Session,
        src: &str,
        dst: &str,
    ) -> Result<Option<(String, Condition)>> {
        let backend = session.drive().backend();
        let marker = format!("{dst}/{FOLDER_MARKER}");
        let same = same_file(src, dst);
        if same {
            let own = format!("{src}/{FOLDER_MARKER}");
            if backend.head(&marker).await?.is_some_and(|m| m.key == own) {
                return Ok(None);
            }
        }
        let taken = |e| match e {
            Error::Precondition(_) => exists(dst),
            e => e,
        };
        let claim = session.claim_folder(dst).await.map_err(taken)?;
        let cond = Condition::IfMatch(claim.etag);
        if same {
            return Ok(Some((marker, cond)));
        }
        // Files alone make a folder too, and may be new since the check.
        let free = match backend.list_dir(&format!("{dst}/")).await {
            Ok((files, folders)) if folders.is_empty() && files.iter().all(|m| m.key == marker) => {
                return Ok(Some((marker, cond)));
            }
            Ok(_) => exists(dst),
            Err(e) => e,
        };
        if let Err(e) = session.release_folder(&marker, cond).await {
            tracing::warn!(error = %e, "drive: a failed rename left {marker}");
        }
        Err(free)
    }

    /// Copies every object to its new key, then deletes the old ones, but
    /// not one that was written again meanwhile ([`Session::delete_moved`]). A
    /// failure before the first delete takes the copies back, unless they
    /// replaced something (`replaces`), and `claim`, the new folder's marker
    /// when it is there already (see [`Vfs::claim_target`]).
    async fn move_objects(
        &self,
        session: &Session,
        moves: &[(ObjectMeta, String)],
        mode: RenameMode,
        replaces: bool,
        claim: Option<(String, Condition)>,
    ) -> Result<()> {
        let backend = session.drive().backend();
        let is_marker = |key: &str| name_of(key) == FOLDER_MARKER || is_placeholder(key);
        let mut made: Vec<(&str, Condition)> = vec![];
        if let Some((marker, cond)) = &claim {
            made.push((marker, cond.clone()));
        }
        let mut failed = None;
        for (ObjectMeta { key, .. }, target) in moves {
            if claim.as_ref().is_some_and(|(marker, _)| marker == target) {
                continue;
            }
            let there = if is_marker(key) || same_file(key, target) {
                backend.head(target).await
            } else {
                Ok(None)
            };
            let copied = match &there {
                Err(e) => Err(e.clone()),
                Ok(_) if is_marker(key) => session
                    .mkdir(&parent_of(target))
                    .await
                    .map(|_| Condition::None),
                // The same file under another case: this renames it.
                Ok(Some(m)) if m.key == *key => session
                    .copy(key, target)
                    .await
                    .map(|m| Condition::IfMatch(m.etag)),
                Ok(_) => match mode {
                    RenameMode::NoReplace => session.copy_new(key, target).await,
                    RenameMode::Replace => session.copy(key, target).await,
                }
                .map(|m| Condition::IfMatch(m.etag)),
            };
            match copied {
                Ok(cond) if !replaces && matches!(there, Ok(None)) => made.push((target, cond)),
                Ok(_) => {}
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        if failed.is_none() {
            for (i, (ObjectMeta { key, etag, .. }, target)) in moves.iter().enumerate() {
                // Gone already where both names are one file.
                if same_file(key, target) && backend.head(key).await?.is_none_or(|m| m.key != *key)
                {
                    continue;
                }
                let deleted = if is_marker(key) {
                    let _ = backend.delete(key, Condition::None).await;
                    Ok(())
                } else {
                    session.delete_moved(key, etag).await
                };
                match deleted {
                    Ok(()) => {}
                    Err(e) if i == 0 => {
                        failed = Some(e);
                        break;
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        let Some(e) = failed else {
            return Ok(());
        };
        // The claim last: until then nobody else takes the name.
        for (target, cond) in made.into_iter().rev() {
            let undone = if is_marker(target) {
                session.release_folder(target, cond).await
            } else {
                session.delete(target, cond).await
            };
            if let Err(e) = undone {
                tracing::warn!(error = %e, "drive: a failed rename left a copy at {target}");
            }
        }
        Err(e)
    }

    /// Renames a file written here and not uploaded yet: its spool uploads
    /// as `dst`, then `src` goes. `false` when `src` has no spool. The spool
    /// stays `src`'s until `dst` is stored, and nothing is deleted before
    /// that, so after a failure (a secret in the file, a full disk) `src` is
    /// in the store as it was and still pending with its content.
    async fn rename_spooled(&self, src: &str, dst: &str, mode: RenameMode) -> Result<bool> {
        let (spool, base, generation, claim) = {
            let mut d = self.dirty.lock().unwrap();
            let Some(x) = d.get(src) else {
                return Ok(false);
            };
            let (spool, base) = (x.spool.clone(), x.base_etag.clone());
            let generation = x.generation.load(Ordering::SeqCst);
            if mode == RenameMode::NoReplace && d.contains_key(dst) {
                return Err(exists(dst));
            }
            if let Some(k) = [src, dst]
                .into_iter()
                .find(|k| d.get(*k).is_some_and(Dirty::claimed))
            {
                return Err(Error::Backend(format!("{k} is still uploading")));
            }
            let claim = Arc::new(());
            for k in [src, dst] {
                if let Some(x) = d.get_mut(k) {
                    x.claim = Arc::downgrade(&claim);
                }
            }
            (spool, base, generation, claim)
        };
        let session = self.session();
        let delete_src = || async {
            match &base {
                Some(etag) => session.delete_moved(src, etag).await,
                // New here, so what the store has is another writer's.
                None => Ok(()),
            }
        };
        if let Some(f) = &self.feed {
            let size = fs::metadata(&spool).map(|m| m.len()).unwrap_or(0);
            f.event("upload_started", dst, "", size, "", "");
        }
        let backend = session.drive().backend();
        let same_file = same_file(src, dst);
        let stored: Result<ObjectMeta> = async {
            let cond = match mode {
                RenameMode::Replace => Condition::None,
                // A disk that ignores case has `src` at the new name: one
                // write gives that file its name and content.
                RenameMode::NoReplace if same_file => match backend.head(dst).await? {
                    Some(m) if m.key == src => Condition::IfMatch(m.etag),
                    _ => Condition::IfNoneMatch,
                },
                RenameMode::NoReplace => Condition::IfNoneMatch,
            };
            let meta = session.write_file(dst, &spool, cond).await?;
            // There, deleting the old name would delete the new one.
            if same_file && backend.head(src).await?.is_none_or(|m| m.key != src) {
                return Ok(meta);
            }
            if let Err(e) = delete_src().await {
                if mode == RenameMode::NoReplace {
                    let made = Condition::IfMatch(meta.etag);
                    let _ = session.delete(dst, made).await;
                }
                return Err(e);
            }
            Ok(meta)
        }
        .await;
        let mut d = self.dirty.lock().unwrap();
        drop(claim);
        let meta = match stored {
            Ok(meta) => meta,
            Err(e) => {
                drop(d);
                if let Some(f) = &self.feed {
                    f.event("upload_failed", dst, "", 0, "", &e.to_string());
                }
                return Err(e);
            }
        };
        // Unsaved writes to the file that was replaced go with it.
        if mode == RenameMode::Replace
            && let Some(x) = d.remove(dst)
        {
            let _ = fs::remove_file(x.spool);
        }
        let mut pending = None;
        if let Some(mut x) = d.remove(src) {
            if x.is_still(generation) {
                let _ = fs::remove_file(x.spool);
            } else {
                // Written again during the upload: the rest follows as
                // `dst`, or stays when a new file took that name since.
                if d.contains_key(dst) {
                    d.insert(src.to_string(), x);
                } else {
                    pending = Some(fs::metadata(&x.spool).map(|m| m.len()).unwrap_or(0));
                    x.base_etag = Some(meta.etag.clone());
                    d.insert(dst.to_string(), x);
                }
            }
        }
        drop(d);
        if let Some(f) = &self.feed {
            f.event("upload_done", dst, "", meta.size, &meta.version, "");
            f.set_pending(src, None);
            f.set_pending(dst, pending);
        }
        self.invalidate_key(src);
        self.invalidate_key(dst);
        Ok(true)
    }

    /// Uploads `key`'s spool now (a close or an fsync). No-op when clean.
    pub async fn flush(&self, key: &str) -> Result<()> {
        let deadline = Instant::now() + FLUSH_DEADLINE;
        let (spool, by, base, generation, claim) = loop {
            match self.dirty.lock().unwrap().get_mut(key) {
                Some(x) if !x.claimed() => {
                    let claim = Arc::new(());
                    x.claim = Arc::downgrade(&claim);
                    let generation = x.generation.load(Ordering::SeqCst);
                    let base = x.base_etag.clone();
                    break (x.spool.clone(), x.by.clone(), base, generation, claim);
                }
                // On its way already. Wait for that upload; whatever it
                // leaves behind (it failed, or there is more by now) is
                // uploaded here.
                Some(_) => {}
                None => return Ok(()),
            }
            if Instant::now() >= deadline {
                return Err(Error::Backend(format!("{key} is still uploading")));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        let r = self.upload(key, &spool, by, base.as_deref()).await;
        let mut d = self.dirty.lock().unwrap();
        drop(claim);
        match r {
            Ok(meta) => {
                let clean = d.get_mut(key).is_some_and(|x| x.is_still(generation));
                if clean {
                    if let Some(x) = d.remove(key) {
                        let _ = fs::remove_file(x.spool);
                    }
                    if let Some(f) = &self.feed {
                        f.set_pending(key, None);
                    }
                } else if let Some(x) = d.get_mut(key) {
                    // Written again during the upload: base the next upload
                    // on what just landed.
                    x.base_etag = Some(meta.etag.clone());
                }
                drop(d);
                self.invalidate_key(key);
                Ok(())
            }
            Err(e) => {
                if let Some(x) = d.get_mut(key) {
                    x.failed_at = Some(Instant::now());
                }
                drop(d);
                if let Some(f) = &self.feed {
                    f.event("upload_failed", key, "", 0, "", &e.to_string());
                }
                Err(e)
            }
        }
    }

    async fn upload(
        &self,
        key: &str,
        spool: &Path,
        by: Context,
        base: Option<&str>,
    ) -> Result<ObjectMeta> {
        let session = self.drive.session(by);
        let backend = session.drive().backend();
        let size = fs::metadata(spool).map(|m| m.len()).unwrap_or(0);
        if let Some(f) = &self.feed {
            f.event("upload_started", key, "", size, "", "");
        }
        let feed = self.feed.as_ref();
        let mut base = base.map(str::to_string);
        for _ in 0..UPLOAD_TRIES {
            let current = backend.head(key).await?;
            // Changed in the store since this spool was based on it: keep the
            // store's version visibly, then land ours (last writer wins).
            if let Some(cur) = &current
                && base.as_ref() != Some(&cur.etag)
            {
                let other = feed
                    .and_then(|f| f.last_writer(key))
                    .unwrap_or_else(|| "another device".into());
                let other_name = feed.map(|f| f.device_name(&other)).unwrap_or(other.clone());
                let copy = conflict_path(key, &other_name, now_ms());
                session.copy(key, &copy).await?;
                base = Some(cur.etag.clone());
                // Kept with the spool: when the write below fails, the next
                // try must not copy the same version again.
                if let Some(x) = self.dirty.lock().unwrap().get_mut(key) {
                    x.base_etag = base.clone();
                    x.lost.push(Conflict {
                        path: key.to_string(),
                        conflict_path: copy,
                        winner_device: feed.map(|f| f.device().id.clone()).unwrap_or_default(),
                        loser_device: other,
                        winner_version: String::new(),
                        loser_version: cur.version.clone(),
                        ts_ms: now_ms(),
                    });
                }
            }
            // Only over what was looked at: a write that lands from now on
            // is a conflict too.
            let cond = match current {
                _ if backend.keeps_both() => Condition::None,
                Some(cur) => Condition::IfMatch(cur.etag),
                None => Condition::IfNoneMatch,
            };
            let meta = match session.write_file(key, spool, cond).await {
                Err(Error::Precondition(_)) => continue,
                r => r?,
            };
            let lost = match self.dirty.lock().unwrap().get_mut(key) {
                Some(x) => std::mem::take(&mut x.lost),
                None => vec![],
            };
            if let Some(f) = feed {
                let detail = if lost.is_empty() { "" } else { "conflict" };
                for mut c in lost {
                    c.winner_version = meta.version.clone();
                    f.conflict(c);
                }
                f.event("upload_done", key, "", meta.size, &meta.version, detail);
            }
            return Ok(meta);
        }
        Err(Error::Backend(format!("{key} keeps changing in the store")))
    }

    /// Uploads every spool idle for [`UPLOAD_IDLE`] (call on a timer from
    /// mounts that have no close). Returns how many uploaded.
    pub async fn upload_idle(&self) -> usize {
        let ready: Vec<String> = self
            .dirty
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, d)| {
                !d.claimed()
                    && d.last_write.elapsed() >= UPLOAD_IDLE
                    && d.failed_at.is_none_or(|t| t.elapsed() >= UPLOAD_RETRY)
            })
            .map(|(k, _)| k.clone())
            .collect();
        let mut n = 0;
        for k in ready {
            if self.flush(&k).await.is_ok() {
                n += 1;
            }
        }
        n
    }

    /// Uploads everything pending (unmount, shutdown).
    pub async fn flush_all(&self) -> Result<()> {
        let keys: Vec<String> = self.dirty.lock().unwrap().keys().cloned().collect();
        let mut first_err = None;
        for k in keys {
            if let Err(e) = self.flush(&k).await {
                first_err.get_or_insert(e);
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    /// Files waiting to upload: `(key, bytes)`.
    pub fn pending(&self) -> Vec<(String, u64)> {
        self.dirty
            .lock()
            .unwrap()
            .iter()
            .map(|(k, d)| {
                (
                    k.clone(),
                    fs::metadata(&d.spool).map(|m| m.len()).unwrap_or(0),
                )
            })
            .collect()
    }

    /// The drive this filesystem serves.
    pub fn drive(&self) -> &Drive {
        &self.drive
    }
}

fn mtime_ms(m: &fs::Metadata) -> u64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Refuses a file that would end at `end` (`None`: past any number).
fn check_size(end: Option<u64>) -> Result<()> {
    match end {
        Some(end) if end <= MAX_OBJECT => Ok(()),
        _ => Err(Error::Invalid("larger than a file can be".into())),
    }
}

fn read_file_range(f: &File, offset: u64, len: u64) -> Result<(Vec<u8>, bool)> {
    let size = f.metadata()?.len();
    if offset >= size {
        return Ok((vec![], true));
    }
    let want = len.min(size - offset) as usize;
    let mut buf = vec![0u8; want];
    let mut done = 0;
    while done < want {
        let n = read_at(f, &mut buf[done..], offset + done as u64)?;
        if n == 0 {
            break;
        }
        done += n;
    }
    buf.truncate(done);
    Ok((buf, offset + done as u64 >= size))
}

#[cfg(unix)]
fn read_at(f: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(f, buf, offset)
}

#[cfg(unix)]
fn write_at(f: &File, buf: &[u8], offset: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(f, buf, offset)
}

#[cfg(windows)]
fn read_at(f: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(f, buf, offset)
}

#[cfg(windows)]
fn write_at(f: &File, buf: &[u8], offset: u64) -> std::io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        done += std::os::windows::fs::FileExt::seek_write(f, &buf[done..], offset + done as u64)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Backend as _;
    use crate::feed::DeviceId;
    use crate::fs::FsBackend;
    use crate::shelf::Shelf;

    fn home(dir: &Path, name: &str, data: &Path) -> (Drive, Arc<Feed>, Arc<Vfs>) {
        let state = dir.join(name);
        let d = Drive::new(Arc::new(FsBackend::new(data)), &state);
        let f = Feed::new(
            &d,
            DeviceId {
                id: format!("dev{name}"),
                name: name.to_uppercase(),
            },
        );
        let v = Vfs::new(&d, Context::user(), None, Some(f.clone()), &state).unwrap();
        (d, f, v)
    }

    async fn find(v: &Vfs, path: &str) -> Result<Attr> {
        let mut ino = ROOT;
        let mut attr = v.getattr(ROOT).await?;
        for c in path.split('/').filter(|c| !c.is_empty()) {
            attr = v.lookup(ino, c).await?;
            ino = attr.ino;
        }
        Ok(attr)
    }

    #[tokio::test]
    async fn a_space_volume_becomes_its_agents_view_and_back() {
        let dir = tempfile::tempdir().unwrap();
        let d = Drive::new(
            Arc::new(FsBackend::new(dir.path().join("data"))),
            dir.path().join("state"),
        );
        d.grant_migrated("space:local-lab", "public/", crate::acl::Mode::Read, "test")
            .unwrap();
        let v = Vfs::new(
            &d,
            Context::space("local:lab"),
            None,
            None,
            &dir.path().join("m"),
        )
        .unwrap();
        let names = |v: Arc<Vfs>| async move {
            v.readdir(ROOT)
                .await
                .unwrap()
                .into_iter()
                .map(|(n, _)| n)
                .collect::<Vec<_>>()
        };
        assert_eq!(names(v.clone()).await, ["public", "spaces"]);
        // A spooled Space write lands as the Space before the switch.
        let folder = find(&v, "spaces").await.unwrap();
        let lab = v.readdir(folder.ino).await.unwrap()[0].1.clone();
        let f = v.create(lab.ino, "space.txt").await.unwrap();
        v.write(f.ino, 0, b"from the space").await.unwrap();
        v.set_context(Context::agent("ada", Some("local:lab")))
            .await
            .unwrap();
        assert!(v.pending().is_empty());
        let (events, _) = d.audit().tail(50).unwrap();
        let wrote = events
            .iter()
            .find(|e| e.path == "spaces/local-lab/space.txt" && e.action == "write")
            .expect("the Space's write is audited");
        assert_eq!(wrote.principal, "space:local-lab");
        assert_eq!(names(v.clone()).await, ["agents", "public", "spaces"]);
        let home = find(&v, "agents/ada").await.unwrap();
        let n = v.create(home.ino, "memory.md").await.unwrap();
        v.write(n.ino, 0, b"remember").await.unwrap();
        v.set_context(Context::space("local:lab")).await.unwrap();
        assert_eq!(
            d.session(Context::agent("ada", None))
                .read("agents/ada/memory.md", None)
                .await
                .unwrap()
                .0,
            b"remember"
        );
        assert_eq!(names(v.clone()).await, ["public", "spaces"]);
        assert!(find(&v, "agents/ada").await.is_err());
    }

    #[tokio::test]
    async fn a_file_that_cannot_upload_does_not_keep_the_agents_view_open() {
        let dir = tempfile::tempdir().unwrap();
        let d = Drive::open_local(dir.path());
        let (ada, lab) = (
            Context::agent("ada", Some("local:lab")),
            Context::space("local:lab"),
        );
        let v = Vfs::new(&d, ada.clone(), None, None, &dir.path().join("m")).unwrap();
        let home = find(&v, "agents/ada").await.unwrap();
        let f = v.create(home.ino, "notes.md").await.unwrap();
        let leak = format!("key {}{}\n", "AKIA", "ABCDEFGHIJKLMNOP");
        v.write(f.ino, 0, leak.as_bytes()).await.unwrap();
        // The agent is done: the Space's own view is back.
        v.set_context(lab).await.unwrap();
        assert_eq!(v.context().principal.id(), "space:local-lab");
        assert!(find(&v, "agents/ada").await.is_err());
        // Nor does a handle from before reach what is left.
        for r in [
            v.read(f.ino, 0, 100).await.map(|_| ()),
            v.write(f.ino, 0, b"x").await.map(|_| ()),
            v.getattr(f.ino).await.map(|_| ()),
        ] {
            assert!(r.is_err());
        }
        // Nothing is lost: the agent finds its file, and mends it.
        assert_eq!(v.pending().len(), 1);
        v.set_context(ada).await.unwrap();
        let f = find(&v, "agents/ada/notes.md").await.unwrap();
        assert_eq!(v.read(f.ino, 0, 100).await.unwrap().0, leak.as_bytes());
        v.truncate(f.ino, 0).await.unwrap();
        v.write(f.ino, 0, b"likes tea").await.unwrap();
        // Uploaded after the switch, it is still the agent's write.
        *v.ctx.write().unwrap() = Context::space("local:lab");
        v.flush("agents/ada/notes.md").await.unwrap();
        assert!(v.pending().is_empty());
        let (events, _) = d.audit().tail(50).unwrap();
        let wrote = events
            .iter()
            .find(|e| e.path == "agents/ada/notes.md" && e.action == "write")
            .expect("the agent's write is audited");
        assert_eq!(wrote.principal, "agent:ada");
    }

    #[tokio::test]
    async fn a_revoked_grant_ends_at_the_mount_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let d = Drive::open_local(dir.path());
        let s = d.session(Context::user());
        for name in ["plan.md", "later.md"] {
            s.write(
                &format!("agents/bob/outputs/{name}"),
                b"secret".to_vec(),
                Condition::None,
            )
            .await
            .unwrap();
        }
        let v = Vfs::new(
            &d,
            Context::agent("ada", None),
            None,
            None,
            &dir.path().join("m"),
        )
        .unwrap();
        // A grant made while the folder is listed shows at once.
        assert!(find(&v, "agents/bob/outputs").await.is_err());
        let (who, folder) = ("agent:ada", "agents/bob/outputs/");
        let g = d
            .grant_migrated(who, folder, Mode::ReadWrite, "test")
            .unwrap();
        let outputs = find(&v, folder).await.unwrap();
        let f = find(&v, "agents/bob/outputs/plan.md").await.unwrap();
        assert_eq!(v.read(f.ino, 0, 10).await.unwrap().0, b"secret");
        // Unsaved writes too.
        let w = v.create(outputs.ino, "draft.md").await.unwrap();
        v.write(w.ino, 0, b"draft").await.unwrap();
        assert_eq!(v.readdir(outputs.ino).await.unwrap().len(), 3);
        d.revoke(&g.id).unwrap();
        assert!(v.read(f.ino, 0, 10).await.is_err(), "revoked, still read");
        assert!(
            v.readdir(outputs.ino).await.is_err(),
            "revoked, still listed"
        );
        assert!(v.read(w.ino, 0, 10).await.is_err());
        assert!(v.write(w.ino, 0, b"more").await.is_err());
        assert!(find(&v, "agents/bob/outputs").await.is_err());
    }

    #[tokio::test]
    async fn a_listing_read_before_a_change_is_not_cached_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = Staged::meeting(&dir.path().join("data"), false, "public/", 2);
        let d = Drive::new(store.clone(), dir.path().join("state"));
        // Past the store that waits: a session's own calls list the folder.
        let put = store
            .fs
            .put("public/a.md", b"old".to_vec(), Condition::None);
        put.await.unwrap();
        let v = Vfs::new(&d, Context::user(), None, None, &dir.path().join("m")).unwrap();
        let public = find(&v, "public").await.unwrap().ino;
        let slow = tokio::spawn({
            let v = v.clone();
            async move { v.readdir(public).await.unwrap().len() }
        });
        // The listing was read; the file goes before the reader gets to it.
        let (_, barrier, left) = &store.meet;
        while left.load(Ordering::SeqCst) == 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        left.store(0, Ordering::SeqCst); // Only that one waits.
        let gone = store.fs.delete("public/a.md", Condition::None);
        gone.await.unwrap();
        v.invalidate_key("public/a.md");
        barrier.wait().await;
        assert_eq!(slow.await.unwrap(), 1);
        assert!(v.readdir(public).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn mounted_volumes_appear_in_the_view_and_read_only_ones_refuse_writes() {
        let dir = tempfile::tempdir().unwrap();
        let d = Drive::new(
            Arc::new(FsBackend::new(dir.path().join("data"))),
            dir.path().join("state"),
        );
        d.grant_migrated("space:local-lab", "public/", crate::acl::Mode::Read, "test")
            .unwrap();
        let user = d.session(Context::user());
        for k in [
            "volumes/rw/a.txt",
            "volumes/ro/b.txt",
            "volumes/hidden/c.txt",
        ] {
            user.write(k, b"x".to_vec(), crate::Condition::None)
                .await
                .unwrap();
        }
        let ctx = Context::space("local:lab").with_mounts(vec![
            crate::acl::MountAccess {
                prefix: "volumes/rw/".into(),
                mode: Mode::ReadWrite,
            },
            crate::acl::MountAccess {
                prefix: "volumes/ro/".into(),
                mode: Mode::Read,
            },
        ]);
        let v = Vfs::new(&d, ctx, None, None, &dir.path().join("m")).unwrap();
        let list = |ino| {
            let v = v.clone();
            async move {
                v.readdir(ino)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|(n, _)| n)
                    .collect::<Vec<_>>()
            }
        };
        assert_eq!(list(ROOT).await, ["public", "spaces", "volumes"]);
        let vols = find(&v, "volumes").await.unwrap();
        assert_eq!(list(vols.ino).await, ["ro", "rw"]);
        assert!(find(&v, "volumes/hidden").await.is_err());
        let rw = find(&v, "volumes/rw").await.unwrap();
        let n = v.create(rw.ino, "new.txt").await.unwrap();
        v.write(n.ino, 0, b"hi").await.unwrap();
        v.flush("volumes/rw/new.txt").await.unwrap();
        assert_eq!(
            user.read("volumes/rw/new.txt", None).await.unwrap().0,
            b"hi"
        );
        let ro = find(&v, "volumes/ro").await.unwrap();
        assert!(v.create(ro.ino, "no.txt").await.is_err());
        let b = find(&v, "volumes/ro/b.txt").await.unwrap();
        assert_eq!(v.read(b.ino, 0, 10).await.unwrap().0, b"x");
        assert!(v.write(b.ino, 0, b"y").await.is_err());
    }

    #[tokio::test]
    async fn files_round_trip_through_the_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        let (d, _f, v) = home(dir.path(), "a", &dir.path().join("data"));
        let public = find(&v, "public").await.unwrap();
        assert!(public.is_dir);
        let a = v.create(public.ino, "notes.md").await.unwrap();
        v.write(a.ino, 0, b"hello ").await.unwrap();
        v.write(a.ino, 6, b"world").await.unwrap();
        // Visible before upload, from the spool.
        assert_eq!(
            v.read(a.ino, 0, 100).await.unwrap(),
            (b"hello world".to_vec(), true)
        );
        assert_eq!(v.pending().len(), 1);
        v.flush("public/notes.md").await.unwrap();
        assert!(v.pending().is_empty());
        let s = d.session(Context::user());
        assert_eq!(
            s.read("public/notes.md", None).await.unwrap().0,
            b"hello world"
        );
        // A partial overwrite of an uploaded file copies it in first.
        v.write(a.ino, 0, b"HELLO").await.unwrap();
        v.flush("public/notes.md").await.unwrap();
        assert_eq!(
            s.read("public/notes.md", None).await.unwrap().0,
            b"HELLO world"
        );
        assert_eq!(s.history("public/notes.md").await.unwrap().len(), 2);
        // Read through the store (not the spool) at an offset.
        assert_eq!(v.read(a.ino, 6, 3).await.unwrap(), (b"wor".to_vec(), false));
        // Folders, listings, renames (inode kept), removal.
        let docs = v.mkdir(public.ino, "docs").await.unwrap();
        let names: Vec<String> = v
            .readdir(public.ino)
            .await
            .unwrap()
            .into_iter()
            .map(|x| x.0)
            .collect();
        assert_eq!(names, ["docs", "notes.md"]);
        v.rename(public.ino, "notes.md", docs.ino, "moved.md")
            .await
            .unwrap();
        assert_eq!(v.key_of(a.ino).unwrap(), "public/docs/moved.md");
        assert_eq!(v.read(a.ino, 0, 5).await.unwrap().0, b"HELLO");
        assert!(find(&v, "public/notes.md").await.is_err());
        v.rename(public.ino, "docs", public.ino, "docs2")
            .await
            .unwrap();
        assert_eq!(v.key_of(a.ino).unwrap(), "public/docs2/moved.md");
        assert_eq!(
            s.read("public/docs2/moved.md", None).await.unwrap().0,
            b"HELLO world"
        );
        let docs2 = find(&v, "public/docs2").await.unwrap();
        assert_eq!(
            errno(&v.rmdir(public.ino, "docs2").await.unwrap_err()),
            libc_errno::ENOTEMPTY
        );
        v.unlink(docs2.ino, "moved.md").await.unwrap();
        v.rmdir(public.ino, "docs2").await.unwrap();
        assert!(v.readdir(public.ino).await.unwrap().is_empty());
        // Finder metadata stays local; reserved names are refused.
        let ds = v.create(public.ino, ".DS_Store").await.unwrap();
        v.write(ds.ino, 0, b"finder").await.unwrap();
        assert!(v.pending().is_empty());
        assert!(s.read("public/.DS_Store", None).await.is_err());
        assert_eq!(v.readdir(public.ino).await.unwrap()[0].0, ".DS_Store");
        assert_eq!(
            errno(&v.create(public.ino, ".cua-lease").await.unwrap_err()),
            libc_errno::EINVAL
        );
    }

    #[tokio::test]
    async fn a_space_cannot_move_its_history_away_or_into_place() {
        let dir = tempfile::tempdir().unwrap();
        let d = Drive::open_local(dir.path());
        let user = d.session(Context::user());
        for k in ["sessions/s1/fence", "box/thread.txt"] {
            let k = format!("spaces/local-lab/{k}");
            user.write(&k, b"true".to_vec(), Condition::None)
                .await
                .unwrap();
        }
        user.mkdir("spaces/local-lab/sessions/empty").await.unwrap();
        let v = Vfs::new(
            &d,
            Context::space("local:lab"),
            None,
            None,
            &dir.path().join("m"),
        )
        .unwrap();
        let own = find(&v, "spaces/local-lab").await.unwrap();
        for (from, to) in [
            ("sessions", "old"),
            ("box", "Sessions"),
            ("box", "SESSIONS"),
            ("box", "Thread"),
        ] {
            let e = v.rename(own.ino, from, own.ino, to).await.unwrap_err();
            assert_eq!(errno(&e), libc_errno::EACCES, "{from} -> {to}");
        }
        assert!(v.create(own.ino, ".CUA-lease").await.is_err());
        let keys: Vec<String> = d
            .backend()
            .list("spaces/local-lab/")
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.key)
            .collect();
        assert_eq!(
            keys,
            [
                "spaces/local-lab/box/thread.txt",
                "spaces/local-lab/sessions/empty/.cua-keep",
                "spaces/local-lab/sessions/s1/fence",
            ]
        );
        v.rename(own.ino, "box", own.ino, "box2").await.unwrap();
    }

    async fn keys(d: &Drive, prefix: &str) -> Vec<String> {
        let objects = d.backend().list(prefix).await.unwrap();
        objects.into_iter().map(|m| m.key).collect()
    }

    fn pending_keys(v: &Vfs) -> Vec<String> {
        v.pending().into_iter().map(|(k, _)| k).collect()
    }

    /// A Space with `volumes/rw/` writable and `volumes/ro/` read-only.
    async fn space_with_mounts(dir: &Path) -> (Drive, Arc<Vfs>) {
        let d = Drive::open_local(dir);
        let user = d.session(Context::user());
        for k in [
            "volumes/rw/keep.txt",
            "volumes/ro/b.txt",
            "spaces/local-lab/sessions/s1/fence",
        ] {
            user.write(k, b"true".to_vec(), Condition::None)
                .await
                .unwrap();
        }
        let mount = |prefix: &str, mode| crate::acl::MountAccess {
            prefix: prefix.into(),
            mode,
        };
        let ctx = Context::space("local:lab").with_mounts(vec![
            mount("volumes/rw/", Mode::ReadWrite),
            mount("volumes/ro/", Mode::Read),
        ]);
        let v = Vfs::new(&d, ctx, None, None, &dir.join("m")).unwrap();
        (d, v)
    }

    #[tokio::test]
    async fn a_refused_rename_of_unsaved_writes_leaves_them_where_they_were() {
        let dir = tempfile::tempdir().unwrap();
        let (d, v) = space_with_mounts(dir.path()).await;
        let own = find(&v, "spaces/local-lab").await.unwrap();
        let sessions = find(&v, "spaces/local-lab/sessions/s1").await.unwrap();
        let ro = find(&v, "volumes/ro").await.unwrap();
        let f = v.create(own.ino, "note.txt").await.unwrap();
        v.write(f.ino, 0, b"mine").await.unwrap();
        let src = "spaces/local-lab/note.txt";
        for (to_dir, to) in [
            (sessions.ino, "fence"),
            (sessions.ino, "new"),
            (own.ino, "Thread"),
            (ro.ino, "b.txt"),
            (ro.ino, "new"),
        ] {
            let e = v.rename(own.ino, "note.txt", to_dir, to).await.unwrap_err();
            assert_eq!(e.tag(), "forbidden", "{to}");
            assert_eq!(pending_keys(&v), [src], "{to}");
            match v.lookup(to_dir, to).await {
                Ok(a) => {
                    assert!(!a.writable, "{to}");
                    assert_eq!(v.read(a.ino, 0, 10).await.unwrap().0, b"true");
                }
                Err(e) => assert_eq!(e.tag(), "not_found", "{to}"),
            }
        }
        assert_eq!(v.key_of(f.ino).unwrap(), src);
        assert_eq!(v.read(f.ino, 0, 10).await.unwrap().0, b"mine");
        v.flush(src).await.unwrap();
        assert_eq!(
            keys(&d, "spaces/").await,
            [src, "spaces/local-lab/sessions/s1/fence"]
        );
        assert_eq!(keys(&d, "volumes/ro/").await, ["volumes/ro/b.txt"]);
    }

    #[tokio::test]
    async fn a_rename_whose_upload_fails_leaves_the_source_pending() {
        let dir = tempfile::tempdir().unwrap();
        let d = Drive::open_local(dir.path());
        let ctx = Context::agent("ada", Some("local:lab"));
        let v = Vfs::new(&d, ctx, None, None, &dir.path().join("m")).unwrap();
        let own = find(&v, "spaces/local-lab").await.unwrap();
        let home = find(&v, "agents/ada").await.unwrap();
        let src = "spaces/local-lab/a.txt";
        let f = v.create(own.ino, "a.txt").await.unwrap();
        v.flush(src).await.unwrap();
        // The scanner refuses this only once it lands in an agent's home.
        let leak = format!("key {}{}\n", "AKIA", "ABCDEFGHIJKLMNOP");
        v.write(f.ino, 0, leak.as_bytes()).await.unwrap();
        let e = v
            .rename(own.ino, "a.txt", home.ino, "a.txt")
            .await
            .unwrap_err();
        assert_eq!(e.tag(), "secret_detected");
        assert_eq!(pending_keys(&v), [src]);
        assert!(v.lookup(home.ino, "a.txt").await.is_err());
        assert_eq!(keys(&d, "").await, [src]);
        // The same rename goes through once the content is fine, replacing
        // unsaved writes at the target.
        v.truncate(f.ino, 0).await.unwrap();
        v.write(f.ino, 0, b"tea").await.unwrap();
        let old = v.create(home.ino, "a.txt").await.unwrap();
        v.write(old.ino, 0, b"replaced").await.unwrap();
        v.rename(own.ino, "a.txt", home.ino, "a.txt").await.unwrap();
        assert!(v.pending().is_empty());
        assert_eq!(keys(&d, "").await, ["agents/ada/a.txt"]);
        assert_eq!(v.read(f.ino, 0, 10).await.unwrap().0, b"tea");
        assert_eq!(fs::read_dir(dir.path().join("m/spool")).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn unsaved_writes_survive_a_rename_to_the_same_name_or_another_case() {
        let dir = tempfile::tempdir().unwrap();
        let (d, _f, v) = home(dir.path(), "a", &dir.path().join("data"));
        let public = find(&v, "public").await.unwrap();
        let f = v.create(public.ino, "Note.md").await.unwrap();
        v.write(f.ino, 0, b"v1").await.unwrap();
        v.flush("public/Note.md").await.unwrap();
        v.write(f.ino, 0, b"v2").await.unwrap();
        for to in ["Note.md", "note.md"] {
            v.rename(public.ino, "Note.md", public.ino, to)
                .await
                .unwrap();
            assert_eq!(v.read(f.ino, 0, 10).await.unwrap().0, b"v2", "{to}");
        }
        assert!(v.pending().is_empty());
        let user = d.session(Context::user());
        assert_eq!(user.read("public/note.md", None).await.unwrap().0, b"v2");
    }

    #[tokio::test]
    async fn a_read_only_file_is_not_copied_out_by_a_rename() {
        let dir = tempfile::tempdir().unwrap();
        let (d, v) = space_with_mounts(dir.path()).await;
        let ro = find(&v, "volumes/ro").await.unwrap();
        let rw = find(&v, "volumes/rw").await.unwrap();
        let e = v
            .rename(ro.ino, "b.txt", rw.ino, "b.txt")
            .await
            .unwrap_err();
        assert_eq!(e.tag(), "forbidden");
        assert_eq!(
            keys(&d, "volumes/").await,
            ["volumes/ro/b.txt", "volumes/rw/keep.txt"]
        );
    }

    async fn read_key(d: &Drive, key: &str) -> Vec<u8> {
        d.backend().get(key, None).await.unwrap().0
    }

    /// A program that still has the old file open does not write into the one
    /// that replaced it.
    #[tokio::test]
    async fn a_replaced_files_handle_does_not_reach_the_new_one() {
        for unsaved in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (d, _, v) = home(dir.path(), "a", &dir.path().join("data"));
            let public = find(&v, "public").await.unwrap().ino;
            // The second is kept on this machine until its rename.
            for (tmp, to) in [("config.new", "config"), ("._notes.x7", "notes")] {
                let old = v.create(public, to).await.unwrap().ino;
                v.write(old, 0, b"old content").await.unwrap();
                let new = v.create(public, tmp).await.unwrap().ino;
                v.write(new, 0, b"new").await.unwrap();
                if !unsaved {
                    v.flush_all().await.unwrap();
                }
                v.rename(public, tmp, public, to).await.unwrap();
                let late = v.write(old, 3, b" and late").await;
                v.flush_all().await.unwrap();
                assert_eq!(read_key(&d, &format!("public/{to}")).await, b"new");
                assert!(matches!(late, Err(Error::NotFound(_))), "{late:?}");
                assert!(!v.knows(old));
                // The new file keeps its own handle under the name.
                assert_eq!(v.lookup(public, to).await.unwrap().ino, new);
                v.write(new, 3, b"er").await.unwrap();
                v.flush_all().await.unwrap();
                assert_eq!(read_key(&d, &format!("public/{to}")).await, b"newer");
            }
        }
    }

    /// `public/` with `a.txt` and `b.txt`, each saved or still pending.
    async fn two_files(dir: &Path, unsaved: [bool; 2]) -> (Drive, Arc<Vfs>, u64) {
        let (d, _f, v) = home(dir, "a", &dir.join("data"));
        let public = find(&v, "public").await.unwrap().ino;
        for (name, unsaved) in ["a.txt", "b.txt"].into_iter().zip(unsaved) {
            let f = v.create(public, name).await.unwrap();
            v.write(f.ino, 0, name.as_bytes()).await.unwrap();
            if !unsaved {
                v.flush(&format!("public/{name}")).await.unwrap();
            }
        }
        (d, v, public)
    }

    #[test]
    fn only_known_rename_flags_are_taken() {
        assert_eq!(RenameMode::from_flags(0).unwrap(), RenameMode::Replace);
        assert_eq!(RenameMode::from_flags(1).unwrap(), RenameMode::NoReplace);
        // EXCHANGE, NOREPLACE with it, WHITEOUT, and one from the future.
        for flags in [2, 3, 4, 5, 8, 1 << 31] {
            let e = RenameMode::from_flags(flags).unwrap_err();
            assert_eq!(errno(&e), libc_errno::EINVAL, "{flags}");
        }
    }

    #[tokio::test]
    async fn a_rename_that_may_not_replace_leaves_both_files() {
        for unsaved in [[false, false], [false, true], [true, false], [true, true]] {
            let dir = tempfile::tempdir().unwrap();
            let (d, v, public) = two_files(dir.path(), unsaved).await;
            for to in ["b.txt", "a.txt"] {
                let e = v
                    .rename_with(public, "a.txt", public, to, RenameMode::NoReplace)
                    .await
                    .unwrap_err();
                assert_eq!(errno(&e), libc_errno::EEXIST, "{unsaved:?} {to}");
            }
            assert_eq!(v.pending().len(), unsaved.iter().filter(|u| **u).count());
            v.flush_all().await.unwrap();
            assert_eq!(keys(&d, "public/").await, ["public/a.txt", "public/b.txt"]);
            assert_eq!(read_key(&d, "public/a.txt").await, b"a.txt");
            assert_eq!(read_key(&d, "public/b.txt").await, b"b.txt");
            // A free name is taken.
            v.rename_with(public, "a.txt", public, "c.txt", RenameMode::NoReplace)
                .await
                .unwrap();
            assert_eq!(keys(&d, "public/").await, ["public/b.txt", "public/c.txt"]);
        }
    }

    #[tokio::test]
    async fn a_rename_replaces_without_a_conflict_copy() {
        for unsaved in [[false, false], [false, true], [true, false], [true, true]] {
            let dir = tempfile::tempdir().unwrap();
            let (d, v, public) = two_files(dir.path(), unsaved).await;
            v.rename(public, "a.txt", public, "b.txt").await.unwrap();
            assert!(v.pending().is_empty(), "{unsaved:?}");
            v.flush_all().await.unwrap();
            assert_eq!(keys(&d, "public/").await, ["public/b.txt"], "{unsaved:?}");
            assert_eq!(read_key(&d, "public/b.txt").await, b"a.txt", "{unsaved:?}");
        }
    }

    /// Two computers take the same free name: the store lets one have it.
    #[tokio::test]
    async fn one_of_two_racing_renames_gets_the_name() {
        for unsaved in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let d = Drive::open_local(dir.path());
            let mut views = vec![];
            for i in 0..4 {
                let state = dir.path().join(format!("m{i}"));
                let v = Vfs::new(&d, Context::user(), None, None, &state).unwrap();
                let public = find(&v, "public").await.unwrap().ino;
                let name = format!("from-{i}");
                let f = v.create(public, &name).await.unwrap();
                v.write(f.ino, 0, name.as_bytes()).await.unwrap();
                if !unsaved {
                    v.flush_all().await.unwrap();
                }
                views.push((v, public, name));
            }
            let mut tasks = tokio::task::JoinSet::new();
            for (v, public, name) in views.clone() {
                tasks.spawn(async move {
                    let to = "taken";
                    let r = v
                        .rename_with(public, &name, public, to, RenameMode::NoReplace)
                        .await;
                    (name, r)
                });
            }
            let (won, lost): (Vec<_>, Vec<_>) = tasks
                .join_all()
                .await
                .into_iter()
                .partition(|r| r.1.is_ok());
            assert_eq!(won.len(), 1, "{won:?}");
            assert_eq!(read_key(&d, "public/taken").await, won[0].0.as_bytes());
            for (v, ..) in views {
                v.flush_all().await.unwrap();
            }
            for (name, e) in lost {
                assert_eq!(errno(&e.unwrap_err()), libc_errno::EEXIST);
                let kept = read_key(&d, &format!("public/{name}")).await;
                assert_eq!(kept, name.as_bytes());
            }
        }
    }

    #[tokio::test]
    async fn a_saved_file_survives_a_change_of_case() {
        for mode in [RenameMode::Replace, RenameMode::NoReplace] {
            let dir = tempfile::tempdir().unwrap();
            let (d, v, public) = two_files(dir.path(), [false, false]).await;
            v.rename_with(public, "a.txt", public, "A.txt", mode)
                .await
                .unwrap();
            assert_eq!(keys(&d, "public/").await, ["public/A.txt", "public/b.txt"]);
            assert_eq!(read_key(&d, "public/A.txt").await, b"a.txt");
        }
    }

    /// The local store, with names that differ only in case kept apart
    /// (`cased`, as S3 and most Linux disks do) or as this disk has them,
    /// and with failures and races on demand.
    struct Staged {
        fs: FsBackend,
        cased: bool,
        /// A write of this key fails.
        refuse: Mutex<String>,
        /// A write of this key never ends.
        hang: Mutex<String>,
        /// The first listings of this folder wait for each other.
        meet: (String, tokio::sync::Barrier, std::sync::atomic::AtomicUsize),
    }

    impl Staged {
        fn new(root: &Path, cased: bool) -> Arc<Staged> {
            Staged::meeting(root, cased, "", 0)
        }

        fn meeting(root: &Path, cased: bool, folder: &str, n: usize) -> Arc<Staged> {
            Arc::new(Staged {
                fs: FsBackend::new(root),
                cased,
                refuse: Mutex::default(),
                hang: Mutex::default(),
                meet: (folder.into(), tokio::sync::Barrier::new(n), n.into()),
            })
        }

        fn refuse(&self, key: &str) {
            *self.refuse.lock().unwrap() = key.into();
        }

        fn at(&self, key: &str) -> String {
            let mut out = String::new();
            for c in key.chars() {
                if self.cased && c.is_ascii_uppercase() {
                    out.push('^');
                }
                out.push(if self.cased {
                    c.to_ascii_lowercase()
                } else {
                    c
                });
            }
            out
        }

        fn named(&self, at: &str) -> String {
            let mut out = String::new();
            let mut chars = at.chars();
            while let Some(c) = chars.next() {
                match c {
                    '^' => out.extend(chars.next().map(|c| c.to_ascii_uppercase())),
                    c => out.push(c),
                }
            }
            out
        }

        fn meta(&self, m: ObjectMeta) -> ObjectMeta {
            ObjectMeta {
                key: self.named(&m.key),
                ..m
            }
        }
    }

    #[async_trait::async_trait]
    impl crate::Backend for Staged {
        fn kind(&self) -> &'static str {
            "staged"
        }
        async fn put(&self, key: &str, bytes: Vec<u8>, cond: Condition) -> Result<ObjectMeta> {
            if *self.refuse.lock().unwrap() == key {
                return Err(Error::Backend("no space left on device".into()));
            }
            if *self.hang.lock().unwrap() == key {
                std::future::pending::<()>().await;
            }
            Ok(self.meta(self.fs.put(&self.at(key), bytes, cond).await?))
        }
        async fn get(&self, key: &str, version: Option<&str>) -> Result<(Vec<u8>, ObjectMeta)> {
            let (b, m) = self.fs.get(&self.at(key), version).await?;
            Ok((b, self.meta(m)))
        }
        async fn head(&self, key: &str) -> Result<Option<ObjectMeta>> {
            Ok(self.fs.head(&self.at(key)).await?.map(|m| self.meta(m)))
        }
        async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
            let found = self.fs.list(&self.at(prefix)).await?;
            let mut found: Vec<ObjectMeta> = found.into_iter().map(|m| self.meta(m)).collect();
            found.sort_by(|a, b| a.key.cmp(&b.key));
            Ok(found)
        }
        async fn list_dir(&self, folder: &str) -> Result<(Vec<ObjectMeta>, Vec<String>)> {
            use std::sync::atomic::Ordering::SeqCst;
            let (files, folders) = self.fs.list_dir(&self.at(folder)).await?;
            let (at, barrier, left) = &self.meet;
            let one_less = |n: usize| n.checked_sub(1);
            if at == folder && left.fetch_update(SeqCst, SeqCst, one_less).is_ok() {
                barrier.wait().await;
            }
            Ok((
                files.into_iter().map(|m| self.meta(m)).collect(),
                folders.iter().map(|f| self.named(f)).collect(),
            ))
        }
        async fn delete(&self, key: &str, cond: Condition) -> Result<()> {
            self.fs.delete(&self.at(key), cond).await
        }
        async fn versions(&self, key: &str) -> Result<Vec<crate::VersionInfo>> {
            self.fs.versions(&self.at(key)).await
        }
    }

    /// An upload, a rename or a delete given up half way (a caller's timeout,
    /// an unmount) holds nothing back: what was written uploads next time.
    #[tokio::test]
    async fn an_upload_given_up_half_way_is_made_again() {
        const SOON: Duration = Duration::from_secs(10);
        let given_up = Duration::from_millis(300);
        let dir = tempfile::tempdir().unwrap();
        let store = Staged::new(&dir.path().join("data"), false);
        let d = Drive::new(store.clone(), dir.path().join("state"));
        let v = Vfs::new(&d, Context::user(), None, None, &dir.path().join("m")).unwrap();
        d.session(Context::user()).mkdir("public/").await.unwrap();
        let public = find(&v, "public").await.unwrap().ino;
        let f = v.create(public, "a.txt").await.unwrap().ino;
        v.write(f, 0, b"kept").await.unwrap();

        let hang = |key: &str| *store.hang.lock().unwrap() = key.into();
        hang("public/a.txt");
        assert!(tokio::time::timeout(given_up, v.flush_all()).await.is_err());
        hang("public/b.txt");
        let renamed = v.rename_with(public, "a.txt", public, "b.txt", RenameMode::Replace);
        assert!(tokio::time::timeout(given_up, renamed).await.is_err());

        hang("");
        tokio::time::timeout(SOON, v.flush_all())
            .await
            .expect("still waiting for the upload that was given up")
            .unwrap();
        assert!(v.pending().is_empty());
        assert_eq!(read_key(&d, "public/a.txt").await, b"kept");
    }

    /// A rename to another case that the store refuses, for a secret in the
    /// file or because the write fails, leaves the file under its old name:
    /// what was saved in the store, and what was not yet still pending.
    #[tokio::test]
    async fn a_refused_change_of_case_keeps_the_file() {
        let leak = format!("key {}{}\n", "AKIA", "ABCDEFGHIJKLMNOP");
        for cased in [false, true] {
            for mode in [RenameMode::Replace, RenameMode::NoReplace] {
                for saved in [false, true] {
                    let what = format!("cased {cased}, {mode:?}, saved {saved}");
                    let dir = tempfile::tempdir().unwrap();
                    let store = Staged::new(&dir.path().join("data"), cased);
                    let d = Drive::new(store.clone(), dir.path().join("state"));
                    let user = d.session(Context::user());
                    user.mkdir("agents/ada/").await.unwrap();
                    let v =
                        Vfs::new(&d, Context::user(), None, None, &dir.path().join("m")).unwrap();
                    let ada = find(&v, "agents/ada").await.unwrap().ino;
                    let f = v.create(ada, "Note.md").await.unwrap().ino;
                    v.write(f, 0, b"v1").await.unwrap();
                    if saved {
                        v.flush("agents/ada/Note.md").await.unwrap();
                    }
                    let rename = || v.rename_with(ada, "Note.md", ada, "note.md", mode);
                    let kept = async |body: &[u8]| {
                        let mut want = vec!["agents/ada/.cua-keep"];
                        if saved {
                            want.push("agents/ada/Note.md");
                            assert_eq!(read_key(&d, "agents/ada/Note.md").await, b"v1", "{what}");
                        }
                        assert_eq!(keys(&d, "agents/").await, want, "{what}");
                        assert_eq!(pending_keys(&v), ["agents/ada/Note.md"], "{what}");
                        assert_eq!(v.read(f, 0, 100).await.unwrap().0, body, "{what}");
                    };

                    v.write(f, 0, leak.as_bytes()).await.unwrap();
                    let e = rename().await.unwrap_err();
                    assert_eq!(e.tag(), "secret_detected", "{what}");
                    kept(leak.as_bytes()).await;

                    v.truncate(f, 0).await.unwrap();
                    v.write(f, 0, b"v2").await.unwrap();
                    store.refuse("agents/ada/note.md");
                    let e = rename().await.unwrap_err();
                    assert_eq!(errno(&e), libc_errno::EIO, "{what}");
                    kept(b"v2").await;

                    store.refuse("");
                    rename().await.unwrap();
                    assert!(v.pending().is_empty(), "{what}");
                    assert_eq!(
                        keys(&d, "agents/").await,
                        ["agents/ada/.cua-keep", "agents/ada/note.md"],
                        "{what}"
                    );
                    assert_eq!(read_key(&d, "agents/ada/note.md").await, b"v2", "{what}");
                }
            }
        }
    }

    /// Several computers move a folder to one free name, all of them having
    /// seen it free: one has it, with its own files only, and the others
    /// keep theirs.
    #[tokio::test]
    async fn one_of_several_racing_folder_renames_gets_the_name() {
        const N: usize = 4;
        // With a marker in the folder moved, and with files alone.
        for marked in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let store = Staged::meeting(&dir.path().join("data"), false, "public/taken/", N);
            let d = Drive::new(store, dir.path().join("state"));
            let user = d.session(Context::user());
            let mut tasks = tokio::task::JoinSet::new();
            for i in 0..N {
                if marked {
                    user.mkdir(&format!("public/from-{i}/")).await.unwrap();
                }
                for name in [format!("only-{i}"), "same".into()] {
                    let key = format!("public/from-{i}/{name}");
                    user.write(&key, vec![i as u8], Condition::None)
                        .await
                        .unwrap();
                }
                let state = dir.path().join(format!("m{i}"));
                let v = Vfs::new(&d, Context::user(), None, None, &state).unwrap();
                let public = find(&v, "public").await.unwrap().ino;
                tasks.spawn(async move {
                    let (from, no_replace) = (format!("from-{i}"), RenameMode::NoReplace);
                    let r = v
                        .rename_with(public, &from, public, "taken", no_replace)
                        .await;
                    (i, r)
                });
            }
            let results = tasks.join_all().await;
            let won: Vec<usize> = results
                .iter()
                .filter(|r| r.1.is_ok())
                .map(|r| r.0)
                .collect();
            assert_eq!(won.len(), 1, "{results:?}");
            let own = format!("public/taken/only-{}", won[0]);
            assert_eq!(
                keys(&d, "public/taken/").await,
                ["public/taken/.cua-keep", &own, "public/taken/same"]
            );
            assert_eq!(read_key(&d, "public/taken/same").await, [won[0] as u8]);
            for (i, r) in results {
                let left = keys(&d, &format!("public/from-{i}/")).await;
                match r {
                    Ok(()) => assert!(left.is_empty(), "{left:?}"),
                    Err(e) => {
                        assert_eq!(errno(&e), libc_errno::EEXIST, "{e}");
                        assert_eq!(left.len(), 2 + usize::from(marked), "{left:?}");
                    }
                }
            }
        }
    }

    /// A folder rename that fails gives the name back, and a folder that
    /// changes only case is not in its own way.
    #[tokio::test]
    async fn a_folder_rename_that_may_not_replace_leaves_nothing_behind() {
        for (cased, marked) in [(false, false), (false, true), (true, false), (true, true)] {
            let what = format!("cased {cased}, marked {marked}");
            let dir = tempfile::tempdir().unwrap();
            let store = Staged::new(&dir.path().join("data"), cased);
            let d = Drive::new(store.clone(), dir.path().join("state"));
            let user = d.session(Context::user());
            if marked {
                user.mkdir("public/Pack/").await.unwrap();
            }
            for key in ["public/Pack/a", "public/Pack/sub/b"] {
                user.write(key, key.into(), Condition::None).await.unwrap();
            }
            let before = keys(&d, "").await;
            let v = Vfs::new(&d, Context::user(), None, None, &dir.path().join("m")).unwrap();
            let public = find(&v, "public").await.unwrap().ino;
            let rename = |to| v.rename_with(public, "Pack", public, to, RenameMode::NoReplace);

            store.refuse("public/new/sub/b");
            assert_eq!(errno(&rename("new").await.unwrap_err()), libc_errno::EIO);
            assert_eq!(keys(&d, "").await, before, "{what}");

            store.refuse("");
            for (from, to) in [("Pack", "pack"), ("pack", "new")] {
                v.rename_with(public, from, public, to, RenameMode::NoReplace)
                    .await
                    .unwrap_or_else(|e| panic!("{what}: {from} -> {to}: {e}"));
                assert_eq!(
                    keys(&d, "").await,
                    [
                        format!("public/{to}/.cua-keep"),
                        format!("public/{to}/a"),
                        format!("public/{to}/sub/b")
                    ],
                    "{what}"
                );
            }
            assert_eq!(read_key(&d, "public/new/sub/b").await, b"public/Pack/sub/b");
        }
    }

    #[tokio::test]
    async fn a_folder_only_replaces_an_empty_folder() {
        let dir = tempfile::tempdir().unwrap();
        let (d, v, public) = two_files(dir.path(), [false, false]).await;
        for folder in ["from", "full", "empty"] {
            v.mkdir(public, folder).await.unwrap();
        }
        let from = find(&v, "public/from").await.unwrap().ino;
        let full = find(&v, "public/full").await.unwrap().ino;
        for (at, body) in [(from, "new"), (full, "old")] {
            let f = v.create(at, "x").await.unwrap();
            v.write(f.ino, 0, body.as_bytes()).await.unwrap();
        }
        let (replace, no_replace) = (RenameMode::Replace, RenameMode::NoReplace);
        for (name, to, mode, want) in [
            ("from", "full", replace, libc_errno::ENOTEMPTY),
            ("from", "full", no_replace, libc_errno::EEXIST),
            ("from", "empty", no_replace, libc_errno::EEXIST),
            ("from", "a.txt", replace, libc_errno::EEXIST),
            ("a.txt", "full", replace, libc_errno::EEXIST),
            ("a.txt", "empty", no_replace, libc_errno::EEXIST),
            ("nope", "b.txt", replace, libc_errno::ENOENT),
        ] {
            let r = v.rename_with(public, name, public, to, mode).await;
            assert_eq!(errno(&r.unwrap_err()), want, "{name} -> {to} {mode:?}");
        }
        let e = v.rename(public, "from", from, "inside").await.unwrap_err();
        assert_eq!(errno(&e), libc_errno::EINVAL);
        v.flush_all().await.unwrap();
        assert_eq!(read_key(&d, "public/full/x").await, b"old");
        assert_eq!(read_key(&d, "public/from/x").await, b"new");
        assert_eq!(read_key(&d, "public/a.txt").await, b"a.txt");
        assert_eq!(read_key(&d, "public/b.txt").await, b"b.txt");

        // Unsaved writes inside move with the folder.
        let x = find(&v, "public/from/x").await.unwrap().ino;
        v.write(x, 0, b"NEW").await.unwrap();
        v.rename(public, "from", public, "empty").await.unwrap();
        assert!(v.pending().is_empty());
        assert_eq!(read_key(&d, "public/empty/x").await, b"NEW");
        assert!(keys(&d, "public/from/").await.is_empty());
        v.rename_with(public, "empty", public, "fresh", no_replace)
            .await
            .unwrap();
        assert_eq!(read_key(&d, "public/fresh/x").await, b"NEW");
    }

    #[tokio::test]
    async fn a_local_only_file_is_not_replaced_either() {
        let dir = tempfile::tempdir().unwrap();
        let (_d, v, public) = two_files(dir.path(), [false, false]).await;
        for name in ["._a", "._b"] {
            let f = v.create(public, name).await.unwrap();
            v.write(f.ino, 0, name.as_bytes()).await.unwrap();
        }
        let rename = |to| v.rename_with(public, "._a", public, to, RenameMode::NoReplace);
        assert_eq!(errno(&rename("._b").await.unwrap_err()), libc_errno::EEXIST);
        assert_eq!(fs::read(v.local_path("public/._b")).unwrap(), b"._b");
        rename("._c").await.unwrap();
        assert_eq!(fs::read(v.local_path("public/._c")).unwrap(), b"._a");
        assert!(!v.local_path("public/._a").exists());
    }

    #[tokio::test]
    async fn a_folder_rename_moves_everything_or_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (d, v) = space_with_mounts(dir.path()).await;
        d.grant_migrated("space:local-lab", "spaces/", Mode::ReadWrite, "test")
            .unwrap();
        let b = d.backend();
        for k in [
            "volumes/rw/pack/a.txt",
            "volumes/rw/pack/sessions/s1/fence",
            "volumes/rw/home/a.txt",
            "volumes/rw/home/z/.cua-lease",
            "volumes/rw/plain/not-a-marker.cua-keep",
            "volumes/rw/plain/empty/.cua-keep",
        ] {
            b.put(k, b"x".to_vec(), Condition::None).await.unwrap();
        }
        let before = keys(&d, "").await;
        let rw = find(&v, "volumes/rw").await.unwrap();
        let spaces = find(&v, "spaces").await.unwrap();
        // `spaces/other/` is writable, `spaces/other/sessions/` is not.
        let e = v
            .rename(rw.ino, "pack", spaces.ino, "other")
            .await
            .unwrap_err();
        assert_eq!(e.tag(), "forbidden");
        assert_eq!(keys(&d, "").await, before);
        // One of the drive's own files inside.
        let e = v.rename(rw.ino, "home", rw.ino, "home2").await.unwrap_err();
        assert_eq!(e.tag(), "invalid_argument");
        assert_eq!(keys(&d, "").await, before);
        // Folder markers move, and a file that only ends like one is a file.
        v.rename(rw.ino, "plain", rw.ino, "moved").await.unwrap();
        assert_eq!(
            keys(&d, "volumes/rw/moved/").await,
            [
                "volumes/rw/moved/empty/.cua-keep",
                "volumes/rw/moved/not-a-marker.cua-keep"
            ]
        );
        assert!(keys(&d, "volumes/rw/plain/").await.is_empty());
    }

    #[tokio::test]
    async fn a_name_that_is_a_path_never_reaches_the_local_folder() {
        let dir = tempfile::tempdir().unwrap();
        let (_d, _f, v) = home(dir.path(), "a", &dir.path().join("data"));
        let public = find(&v, "public").await.unwrap().ino;
        v.create(public, "._mine").await.unwrap();
        let local = dir.path().join("a/local");
        // With `._` there, `local/public/._/../../outside` is `local/outside`.
        fs::create_dir_all(local.join("public/._")).unwrap();
        let outside = local.join("outside");
        fs::write(&outside, b"safe").unwrap();
        for bad in ["._/../../outside", r"._\..\..\outside"] {
            for e in [
                v.rename(public, bad, public, "._stolen").await.unwrap_err(),
                v.rename(public, "._mine", public, bad).await.unwrap_err(),
                v.unlink(public, bad).await.unwrap_err(),
                v.rmdir(public, bad).await.unwrap_err(),
            ] {
                assert_eq!(e.tag(), "invalid_argument", "{bad}");
            }
            assert_eq!(
                v.lookup(public, bad).await.unwrap_err().tag(),
                "not_found",
                "{bad}"
            );
        }
        assert_eq!(fs::read(&outside).unwrap(), b"safe");
        assert!(local.join("public/._mine").is_file());
    }

    #[tokio::test]
    async fn agents_see_their_rules_and_secrets_are_refused_at_upload() {
        let dir = tempfile::tempdir().unwrap();
        let d = Drive::open_local(dir.path());
        d.grant_migrated("agent:ada", "public/", crate::acl::Mode::Read, "test")
            .unwrap();
        let v = Vfs::new(
            &d,
            Context::agent("ada", None),
            None,
            None,
            &dir.path().join("m"),
        )
        .unwrap();
        let agents = find(&v, "agents").await.unwrap();
        let names: Vec<String> = v
            .readdir(agents.ino)
            .await
            .unwrap()
            .into_iter()
            .map(|x| x.0)
            .collect();
        assert_eq!(names, ["ada"]);
        let public = find(&v, "public").await.unwrap();
        assert_eq!(
            errno(&v.create(public.ino, "x").await.unwrap_err()),
            libc_errno::EACCES
        );
        let home = find(&v, "agents/ada").await.unwrap();
        let f = v.create(home.ino, "MEMORY.md").await.unwrap();
        let leak = format!("key {}{}\n", "AKIA", "ABCDEFGHIJKLMNOP");
        v.write(f.ino, 0, leak.as_bytes()).await.unwrap();
        let e = v.flush("agents/ada/MEMORY.md").await.unwrap_err();
        assert_eq!(e.tag(), "secret_detected");
        // Kept locally (never silently dropped) until fixed.
        assert_eq!(v.pending().len(), 1);
        v.truncate(f.ino, 0).await.unwrap();
        v.write(f.ino, 0, b"likes tea").await.unwrap();
        v.flush("agents/ada/MEMORY.md").await.unwrap();
        assert!(v.pending().is_empty());
    }

    #[tokio::test]
    async fn a_concurrent_remote_write_becomes_a_visible_conflict_copy() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("shared");
        let (da, fa, va) = home(dir.path(), "a", &data);
        let (_db, fb, vb) = home(dir.path(), "b", &data);
        fa.spawn();
        fb.spawn();
        let s = da.session(Context::user());
        s.write("public/plan.md", b"v1".to_vec(), Condition::None)
            .await
            .unwrap();
        // B opens and edits (based on v1)...
        let fbid = find(&vb, "public/plan.md").await.unwrap();
        vb.write(fbid.ino, 0, b"B2").await.unwrap();
        // ...while A lands v2 first.
        let faid = find(&va, "public/plan.md").await.unwrap();
        va.write(faid.ino, 0, b"A2").await.unwrap();
        va.flush("public/plan.md").await.unwrap();
        // B's upload finds the store changed: A's content is kept visibly.
        vb.flush("public/plan.md").await.unwrap();
        assert_eq!(s.read("public/plan.md", None).await.unwrap().0, b"B2");
        let st = fb.status();
        assert_eq!(st.conflicts.len(), 1, "{st:?}");
        let c = &st.conflicts[0];
        assert!(
            c.conflict_path.starts_with("public/plan (conflict from "),
            "{c:?}"
        );
        assert_eq!(s.read(&c.conflict_path, None).await.unwrap().0, b"A2");
        // Each file says so.
        let f = fb.file_sync("public/plan.md");
        assert_eq!(
            (f.state.as_str(), f.conflict_path.as_deref()),
            ("conflict", Some(c.conflict_path.as_str()))
        );
        assert_eq!(fb.file_sync(&c.conflict_path).state, "conflict_copy");
        // Nothing lost: all three versions are in the history.
        assert_eq!(s.history("public/plan.md").await.unwrap().len(), 3);
        // A sees B's write through the feed within seconds.
        let t0 = Instant::now();
        loop {
            let a = find(&va, "public/plan.md").await.unwrap();
            if va.read(a.ino, 0, 10).await.unwrap().0 == b"B2" {
                break;
            }
            assert!(
                t0.elapsed() < Duration::from_secs(8),
                "A never saw B's write"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        fa.stop();
        fb.stop();
    }

    /// An S3-compatible store without object versioning, as Cloudflare R2
    /// behaves: a write answers with a version id, but reads report none
    /// and refuse to read a given version. Remote, so the block cache sits
    /// in front of it.
    struct NoVersions(FsBackend);

    fn no_version(m: ObjectMeta) -> ObjectMeta {
        ObjectMeta {
            version: String::new(),
            ..m
        }
    }

    fn refuse_version(version: Option<&str>) -> Result<()> {
        match version {
            Some(v) if !v.is_empty() => Err(Error::Backend("versionId not implemented".into())),
            _ => Ok(()),
        }
    }

    #[async_trait::async_trait]
    impl crate::Backend for NoVersions {
        fn kind(&self) -> &'static str {
            "no-versions"
        }
        fn remote(&self) -> bool {
            true
        }
        async fn put(&self, key: &str, bytes: Vec<u8>, cond: Condition) -> Result<ObjectMeta> {
            Ok(ObjectMeta {
                version: crate::new_id(),
                ..self.0.put(key, bytes, cond).await?
            })
        }
        async fn get(&self, key: &str, version: Option<&str>) -> Result<(Vec<u8>, ObjectMeta)> {
            refuse_version(version)?;
            let (b, m) = self.0.get(key, None).await?;
            Ok((b, no_version(m)))
        }
        async fn get_range(
            &self,
            key: &str,
            version: &str,
            offset: u64,
            len: u64,
        ) -> Result<Vec<u8>> {
            refuse_version(Some(version))?;
            let (b, _) = self.0.get(key, None).await?;
            let start = (offset as usize).min(b.len());
            let end = start.saturating_add(len as usize).min(b.len());
            Ok(b[start..end].to_vec())
        }
        async fn head(&self, key: &str) -> Result<Option<ObjectMeta>> {
            Ok(self.0.head(key).await?.map(no_version))
        }
        async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
            Ok(self
                .0
                .list(prefix)
                .await?
                .into_iter()
                .map(no_version)
                .collect())
        }
        async fn delete(&self, key: &str, cond: Condition) -> Result<()> {
            self.0.delete(key, cond).await
        }
        async fn versions(&self, _: &str) -> Result<Vec<crate::VersionInfo>> {
            Err(Error::Backend("ListObjectVersions not implemented".into()))
        }
    }

    /// One device (a cua home) on `store`, with its own block cache.
    fn device(
        dir: &Path,
        name: &str,
        store: &Arc<dyn crate::Backend>,
    ) -> (Drive, Arc<Feed>, Arc<Vfs>) {
        let state = dir.join(name);
        let d = Drive::new(store.clone(), &state);
        let f = Feed::new(
            &d,
            DeviceId {
                id: format!("dev{name}"),
                name: name.to_string(),
            },
        );
        let cache =
            Arc::new(BlockCache::open(state.join("cache"), crate::cache::MIN_CAPACITY).unwrap());
        let v = Vfs::new(&d, Context::user(), Some(cache), Some(f.clone()), &state).unwrap();
        (d, f, v)
    }

    /// Reads a whole file the way a kernel client does: ranges until EOF.
    async fn read_all(v: &Vfs, ino: u64) -> Vec<u8> {
        let mut out = vec![];
        loop {
            let (b, eof) = v.read(ino, out.len() as u64, 4096).await.unwrap();
            out.extend_from_slice(&b);
            if eof || b.is_empty() {
                return out;
            }
        }
    }

    #[tokio::test]
    async fn another_devices_rewrite_reads_whole_on_a_bucket_without_versions() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn crate::Backend> =
            Arc::new(NoVersions(FsBackend::new(dir.path().join("bucket"))));
        let (oracle, fo, _) = device(dir.path(), "oracle", &store);
        let (_mac, fm, mac) = device(dir.path(), "mac", &store);
        fo.spawn();
        fm.spawn();
        let s = oracle.session(Context::user());
        let key = "public/settings.json";
        s.write(key, br#"{"v":1}"#.to_vec(), Condition::None)
            .await
            .unwrap();
        // The Mac reads it once: its cache now holds that content.
        let f = find(&mac, key).await.unwrap();
        assert_eq!(read_all(&mac, f.ino).await, br#"{"v":1}"#);
        for next in [
            &br#"{"v":2,"name":"Ada","model":"opus"}"#[..], // longer
            &br#"{}"#[..],                                  // shorter
        ] {
            s.write(key, next.to_vec(), Condition::None).await.unwrap();
            // The Mac hears of the change through the feed...
            let t0 = Instant::now();
            while find(&mac, key).await.unwrap().size != next.len() as u64 {
                assert!(
                    t0.elapsed() < Duration::from_secs(8),
                    "the Mac never saw the change"
                );
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            // ...and reads the new content, not the old content cut or padded
            // to the new size.
            let got = read_all(&mac, f.ino).await;
            assert_eq!(
                String::from_utf8_lossy(&got),
                String::from_utf8_lossy(next),
                "the Mac read stale cached bytes"
            );
        }
        fo.stop();
        fm.stop();
    }

    #[tokio::test]
    async fn a_file_reads_back_right_after_it_is_written_on_a_bucket_without_versions() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn crate::Backend> =
            Arc::new(NoVersions(FsBackend::new(dir.path().join("bucket"))));
        let (d, _f, v) = device(dir.path(), "oracle", &store);
        // Through the mount: create, write, close (upload), read.
        let public = find(&v, "public").await.unwrap();
        let a = v.create(public.ino, "a.txt").await.unwrap();
        v.write(a.ino, 0, b"written here").await.unwrap();
        v.flush("public/a.txt").await.unwrap();
        assert_eq!(read_all(&v, a.ino).await, b"written here");
        // Through a tool call (`cua volume put`), then the mount.
        d.session(Context::user())
            .write("public/b.txt", b"put by a tool".to_vec(), Condition::None)
            .await
            .unwrap();
        let b = find(&v, "public/b.txt").await.unwrap();
        assert_eq!(read_all(&v, b.ino).await, b"put by a tool");
    }

    /// `public/a` holding `content`, on a store in memory.
    async fn shelved(dir: &Path, content: &[u8]) -> (Arc<Shelf>, Drive, Arc<Vfs>, u64) {
        let shelf = Arc::new(Shelf::default());
        let d = Drive::new(shelf.clone(), dir);
        d.session(Context::user())
            .write("public/a", content.to_vec(), Condition::None)
            .await
            .unwrap();
        let v = Vfs::new(&d, Context::user(), None, None, dir).unwrap();
        let a = find(&v, "public/a").await.unwrap().ino;
        (shelf, d, v, a)
    }

    /// Files that were written long ago, as their upload timer sees them.
    fn age(v: &Vfs, by: Duration) {
        for x in v.dirty.lock().unwrap().values_mut() {
            x.last_write = x.last_write.checked_sub(by).unwrap();
        }
    }

    /// The mount asks for idle uploads several times a second. One that
    /// failed is not tried again each time, however old the write is.
    #[tokio::test]
    async fn a_failed_upload_waits_before_it_is_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let (shelf, _d, v, a) = shelved(dir.path(), b"old").await;
        v.write(a, 0, b"new").await.unwrap();
        *shelf.refuse_key.lock().unwrap() = Some("public/a".into());
        age(&v, Duration::from_secs(60));
        for _ in 0..5 {
            assert_eq!(v.upload_idle().await, 0);
        }
        assert_eq!(shelf.refused.load(Ordering::SeqCst), 1);
        // A new write is tried as soon as it is idle.
        v.write(a, 0, b"NEW").await.unwrap();
        *shelf.refuse_key.lock().unwrap() = None;
        age(&v, UPLOAD_IDLE);
        assert_eq!(v.upload_idle().await, 1);
        assert_eq!(shelf.get("public/a", None).await.unwrap().0, b"NEW");
    }

    /// The copy's name is longer than the file's, which is nearly as long as
    /// a disk takes: the edit still lands, and the other version is kept.
    #[tokio::test]
    async fn a_conflict_on_a_file_with_a_long_name_keeps_both_versions() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("shared");
        let (da, _fa, va) = home(dir.path(), "a", &data);
        let key = format!("public/{}.md", "n".repeat(240));
        let s = da.session(Context::user());
        s.write(&key, b"v1".to_vec(), Condition::None)
            .await
            .unwrap();
        let file = find(&va, &key).await.unwrap();
        va.write(file.ino, 0, b"A2").await.unwrap();
        s.write(&key, b"B2".to_vec(), Condition::None)
            .await
            .unwrap();
        va.flush(&key).await.unwrap();
        assert_eq!(s.read(&key, None).await.unwrap().0, b"A2");
        let copies: Vec<String> = s
            .ls("public/")
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.path)
            .filter(|p| *p != key)
            .collect();
        assert_eq!(copies.len(), 1, "{copies:?}");
        assert_eq!(s.read(&copies[0], None).await.unwrap().0, b"B2");
    }

    /// The other device's version is copied aside once, not again on every
    /// try of an upload that keeps failing after the copy.
    #[tokio::test]
    async fn a_failing_upload_makes_one_conflict_copy() {
        let dir = tempfile::tempdir().unwrap();
        let (shelf, _d, v, a) = shelved(dir.path(), b"old").await;
        v.write(a, 0, b"new").await.unwrap();
        shelf
            .put("public/a", b"theirs".to_vec(), Condition::None)
            .await
            .unwrap();
        *shelf.refuse_key.lock().unwrap() = Some("public/a".into());
        for _ in 0..3 {
            v.flush("public/a").await.unwrap_err();
            // Copies are named by the second.
            tokio::time::sleep(Duration::from_millis(1100)).await;
        }
        *shelf.refuse_key.lock().unwrap() = None;
        v.flush("public/a").await.unwrap();
        assert_eq!(shelf.get("public/a", None).await.unwrap().0, b"new");
        let mut copies = shelf.list("public/a (conflict").await.unwrap();
        assert_eq!(copies.len(), 1, "{copies:?}");
        let copy = copies.pop().unwrap().key;
        assert_eq!(shelf.get(&copy, None).await.unwrap().0, b"theirs");
    }

    /// A conflict is reported once its winner is stored, also when that took
    /// more than one try.
    #[tokio::test]
    async fn a_conflict_is_reported_after_a_failed_try() {
        let dir = tempfile::tempdir().unwrap();
        let shelf = Arc::new(Shelf::default());
        let d = Drive::new(shelf.clone(), dir.path());
        let id = DeviceId {
            id: "dev".into(),
            name: "DEV".into(),
        };
        let f = Feed::new(&d, id);
        let put = |b: &[u8]| shelf.put("public/a", b.to_vec(), Condition::None);
        put(b"old").await.unwrap();
        let v = Vfs::new(&d, Context::user(), None, Some(f.clone()), dir.path()).unwrap();
        let a = find(&v, "public/a").await.unwrap().ino;
        v.write(a, 0, b"new").await.unwrap();
        put(b"theirs").await.unwrap();
        *shelf.refuse_key.lock().unwrap() = Some("public/a".into());
        v.flush("public/a").await.unwrap_err();
        assert!(f.status().conflicts.is_empty());
        *shelf.refuse_key.lock().unwrap() = None;
        v.flush("public/a").await.unwrap();
        assert_eq!(f.status().conflicts.len(), 1);
    }

    /// A rename is a copy and a delete: what another device writes to the old
    /// name between the two was deleted, though nobody had seen it.
    #[tokio::test]
    async fn a_rename_keeps_what_another_device_writes_to_the_old_name() {
        let theirs = || b"theirs".to_vec();
        for keeps_both in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (shelf, d, v, a) = shelved(dir.path(), b"old").await;
            shelf.both.store(keeps_both, Ordering::SeqCst);
            let s = d.session(Context::user());
            let read = |key: &'static str| {
                let s = &s;
                async move { s.read(key, None).await.map(|(b, _)| b).ok() }
            };
            let public = find(&v, "public").await.unwrap().ino;
            let put = |key: &'static str| shelf.put(key, b"old".to_vec(), Condition::None);
            let after = |key: &str| *shelf.after.lock().unwrap() = Some((key.into(), theirs()));

            // A file in the store.
            after("public/a");
            v.rename(public, "a", public, "b").await.unwrap();
            assert_eq!(read("public/b").await.unwrap(), b"old");
            assert_eq!(read("public/a").await, Some(theirs()));

            // One in a folder; the others move as ever.
            put("public/pack/1").await.unwrap();
            put("public/pack/2").await.unwrap();
            after("public/pack/1");
            v.rename(public, "pack", public, "moved").await.unwrap();
            assert_eq!(read("public/pack/1").await, Some(theirs()));
            assert_eq!(read("public/pack/2").await, None);
            assert_eq!(read("public/moved/1").await.unwrap(), b"old");
            assert_eq!(read("public/moved/2").await.unwrap(), b"old");

            // One with unsaved writes.
            v.write(a, 0, b"new").await.unwrap();
            after("public/b");
            v.rename(public, "b", public, "c").await.unwrap();
            assert_eq!(read("public/c").await.unwrap(), b"new");
            assert_eq!(read("public/b").await, Some(theirs()));

            // One made here, whose name another device took before the upload.
            let n = v.create(public, "n").await.unwrap();
            v.write(n.ino, 0, b"mine").await.unwrap();
            shelf
                .put("public/n", theirs(), Condition::None)
                .await
                .unwrap();
            v.rename(public, "n", public, "m").await.unwrap();
            assert_eq!(read("public/m").await.unwrap(), b"mine");
            assert_eq!(read("public/n").await, Some(theirs()));
        }
    }

    /// The object a cloud console makes for an empty folder (`docs/`) has no
    /// name of its own: listed, it was a file called nothing.
    #[tokio::test]
    async fn a_folder_another_tool_made_in_the_bucket_is_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        let (shelf, d, v, _) = shelved(dir.path(), b"").await;
        for key in ["public/docs/", "public/docs/sub/"] {
            shelf.put(key, vec![], Condition::None).await.unwrap();
        }
        shelf
            .put("public/docs/x", b"x".to_vec(), Condition::None)
            .await
            .unwrap();
        let s = d.session(Context::user());
        let names = |path: &'static str| {
            let s = &s;
            async move {
                let found = s.ls(path).await.unwrap();
                found.into_iter().map(|e| e.name).collect::<Vec<_>>()
            }
        };
        assert_eq!(names("public/docs").await, ["sub", "x"]);
        assert!(names("public/docs/sub").await.is_empty());
        let walked = s.walk("public/docs").await.unwrap();
        assert_eq!(walked.len(), 1);
        assert_eq!(walked[0].key, "public/docs/x");
        let to = dir.path().join("pulled");
        crate::sync::pull_dir(&s, "public/docs/", &to)
            .await
            .unwrap();
        assert_eq!(fs::read(to.join("x")).unwrap(), b"x");

        let public = find(&v, "public").await.unwrap().ino;
        v.rename(public, "docs", public, "moved").await.unwrap();
        assert!(keys(&d, "public/docs/").await.is_empty());
        assert_eq!(names("public/moved").await, ["sub", "x"]);
        shelf
            .put("public/empty/", vec![], Condition::None)
            .await
            .unwrap();
        s.rmdir("public/empty").await.unwrap();
        assert!(keys(&d, "public/empty/").await.is_empty());
    }

    /// An upload that ends while another write is on its way into the file
    /// does not take that write with it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_during_an_upload_is_never_lost() {
        const WRITES: usize = 2000;
        let dir = tempfile::tempdir().unwrap();
        let (_, d, v, a) = shelved(dir.path(), b"").await;
        for i in 0..WRITES {
            let v2 = v.clone();
            let uploads = tokio::spawn(async move { v2.flush("public/a").await });
            v.write(a, i as u64, b"x").await.unwrap();
            uploads.await.unwrap().unwrap();
        }
        v.flush("public/a").await.unwrap();
        let stored = read_key(&d, "public/a").await;
        let lost = stored.iter().filter(|b| **b != b'x').count();
        assert_eq!((stored.len(), lost), (WRITES, 0));
    }

    /// An fsync that finds an upload under way answers for the content, not
    /// for the wait.
    #[tokio::test]
    async fn waiting_for_an_upload_that_fails_is_not_a_success() {
        for failures in [1, 2] {
            let dir = tempfile::tempdir().unwrap();
            let (shelf, d, v, a) = shelved(dir.path(), b"old").await;
            v.write(a, 0, b"new").await.unwrap();
            shelf.slow_ms.store(150, Ordering::SeqCst);
            shelf.refuse.store(failures, Ordering::SeqCst);
            let v2 = v.clone();
            let first = tokio::spawn(async move { v2.flush("public/a").await });
            tokio::time::sleep(Duration::from_millis(50)).await;
            let second = v.flush("public/a").await;
            assert!(first.await.unwrap().is_err());
            let stored = read_key(&d, "public/a").await;
            if failures == 1 {
                second.unwrap();
                assert_eq!(stored, b"new");
            } else {
                assert!(second.is_err());
                assert_eq!(stored, b"old");
            }
        }
    }

    /// Someone else's version lands between the look at the store and the
    /// write: it stays as a conflict copy.
    #[tokio::test]
    async fn a_version_that_lands_during_an_upload_is_kept() {
        for content in [&b"old"[..], b""] {
            let dir = tempfile::tempdir().unwrap();
            let (shelf, d, v, a) = shelved(dir.path(), content).await;
            v.write(a, 0, b"mine").await.unwrap();
            *shelf.first.lock().unwrap() = Some(b"theirs".to_vec());
            v.flush("public/a").await.unwrap();
            assert_eq!(read_key(&d, "public/a").await, b"mine");
            let all = keys(&d, "public/").await;
            let [_, copy] = &all[..] else {
                panic!("a conflict copy: {all:?}");
            };
            assert_eq!(read_key(&d, copy).await, b"theirs");
        }
    }

    /// A store that cannot give the whole file fails the write: saved
    /// without its end, the file would be cut for everyone.
    #[tokio::test]
    async fn a_file_that_cannot_be_read_whole_is_not_saved_cut() {
        let dir = tempfile::tempdir().unwrap();
        let (shelf, d, v, a) = shelved(dir.path(), b"a whole file").await;
        shelf.cut.store(7, Ordering::SeqCst);
        assert_eq!(v.write(a, 0, b"A").await.unwrap_err().tag(), "backend");
        v.flush_all().await.unwrap();
        assert_eq!(read_key(&d, "public/a").await, b"a whole file");
        assert_eq!(fs::read_dir(dir.path().join("spool")).unwrap().count(), 0);
        shelf.cut.store(0, Ordering::SeqCst);
        v.write(a, 0, b"A").await.unwrap();
        v.flush_all().await.unwrap();
        assert_eq!(read_key(&d, "public/a").await, b"A whole file");
    }

    #[tokio::test]
    async fn a_delete_the_store_refuses_keeps_what_was_not_saved_yet() {
        let dir = tempfile::tempdir().unwrap();
        let (shelf, d, v, a) = shelved(dir.path(), b"old").await;
        v.write(a, 0, b"new").await.unwrap();
        shelf.refuse.store(1, Ordering::SeqCst);
        let public = find(&v, "public").await.unwrap().ino;
        v.unlink(public, "a").await.unwrap_err();
        assert_eq!(read_all(&v, a).await, b"new");
        v.flush_all().await.unwrap();
        assert_eq!(read_key(&d, "public/a").await, b"new");
        v.unlink(public, "a").await.unwrap();
        assert!(keys(&d, "public/").await.is_empty());
    }

    /// A program that gave up on a slow delete makes the file again: the
    /// delete, when it ends, takes only what it was for.
    #[tokio::test]
    async fn a_file_made_again_during_its_delete_stays() {
        let dir = tempfile::tempdir().unwrap();
        let (shelf, d, v, a) = shelved(dir.path(), b"old").await;
        let public = find(&v, "public").await.unwrap().ino;
        v.write(a, 0, b"unsaved").await.unwrap();
        shelf.slow_ms.store(150, Ordering::SeqCst);
        let v2 = v.clone();
        let delete = tokio::spawn(async move { v2.unlink(public, "a").await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let again = v.create(public, "a").await.unwrap().ino;
        v.write(again, 0, b"new").await.unwrap();
        delete.await.unwrap().unwrap();
        v.flush_all().await.unwrap();
        assert_eq!(read_key(&d, "public/a").await, b"new");
    }

    #[tokio::test]
    async fn no_file_is_larger_than_a_store_can_hold() {
        let dir = tempfile::tempdir().unwrap();
        let (_, _, v, a) = shelved(dir.path(), b"old").await;
        for r in [
            v.write(a, u64::MAX, b"x").await,
            v.write(a, 1 << 61, b"x").await,
            v.truncate(a, 1 << 61).await,
        ] {
            assert_eq!(r.unwrap_err().tag(), "invalid_argument");
        }
        assert_eq!(read_all(&v, a).await, b"old");
        assert_eq!(v.read(a, u64::MAX, u64::MAX).await.unwrap(), (vec![], true));
    }

    /// A temporary file under a name that stays on this machine, renamed to a
    /// real one (how `rsync` writes `__init__.py`), is stored.
    #[tokio::test]
    async fn a_local_only_file_renamed_to_a_real_name_is_stored() {
        let dir = tempfile::tempdir().unwrap();
        let (d, _, v) = home(dir.path(), "a", &dir.path().join("data"));
        let public = find(&v, "public").await.unwrap().ino;
        for (mode, body) in [
            (RenameMode::NoReplace, b"one"),
            (RenameMode::Replace, b"two"),
        ] {
            let tmp = v.create(public, ".__init__.py.x7Qa2").await.unwrap();
            v.write(tmp.ino, 0, body).await.unwrap();
            v.rename_with(public, ".__init__.py.x7Qa2", public, "__init__.py", mode)
                .await
                .unwrap();
            let there = find(&v, "public/__init__.py").await.unwrap();
            assert_eq!(there.ino, tmp.ino, "an open file stays the same file");
            assert_eq!(v.read(there.ino, 0, 10).await.unwrap().0, body);
            assert!(find(&v, "public/.__init__.py.x7Qa2").await.is_err());
            let stored = d.session(Context::user());
            let (bytes, _) = stored.read("public/__init__.py", None).await.unwrap();
            assert_eq!(bytes, body);
        }
        // Refused, it stays where it was.
        v.create(public, "._x").await.unwrap();
        let e = v
            .rename_with(public, "._x", public, "__init__.py", RenameMode::NoReplace)
            .await
            .unwrap_err();
        assert!(matches!(e, Error::Precondition(_)), "{e:?}");
        assert!(find(&v, "public/._x").await.is_ok());
    }

    /// New keys for the same bucket make a new backend with the same
    /// identity: reads go through it, not through the revoked keys.
    #[tokio::test]
    async fn reads_use_the_backend_the_drive_has_now() {
        let dir = tempfile::tempdir().unwrap();
        let old = Arc::new(Shelf::default());
        let new = Arc::new(Shelf::default());
        for (s, body) in [(&old, b"old"), (&new, b"new")] {
            s.put("public/a.txt", body.to_vec(), Condition::None)
                .await
                .unwrap();
        }
        assert_eq!(old.identity(), new.identity());
        let d = Drive::new(old, dir.path());
        let v = Vfs::new(&d, Context::user(), None, None, &dir.path().join("m")).unwrap();
        let read = async || {
            let a = find(&v, "public/a.txt").await.unwrap();
            v.read(a.ino, 0, 10).await.unwrap().0
        };
        assert_eq!(read().await, b"old");
        d.set_backend(new);
        assert_eq!(read().await, b"new");
    }

    /// The drive takes `notes ` for `notes`: under that name nothing is made,
    /// deleted or replaced.
    #[tokio::test]
    async fn a_name_that_ends_in_a_space_never_reaches_another_file() {
        let dir = tempfile::tempdir().unwrap();
        let (d, v, public) = two_files(dir.path(), [false, false]).await;
        let b = d.backend();
        // As another tool may leave it in a bucket.
        for k in ["public/a.txt ", "public/pack/c ", "public/kept /d"] {
            b.put(k, b"other".to_vec(), Condition::None).await.unwrap();
        }
        let refused = |r: Result<()>| assert_eq!(errno(&r.unwrap_err()), libc_errno::EINVAL);
        refused(v.unlink(public, "a.txt ").await);
        refused(v.create(public, "new ").await.map(|_| ()));
        refused(v.rename(public, "b.txt", public, "a.txt ").await);
        refused(v.rename(public, "a.txt ", public, "b.txt").await);
        refused(v.rename(public, "pack", public, "moved").await);
        let ino = v.lookup(public, "a.txt ").await.unwrap().ino;
        refused(v.write(ino, 0, b"x").await.map(|_| ()));
        for name in ["a.txt", "b.txt"] {
            let key = format!("public/{name}");
            assert_eq!(read_key(&d, &key).await, name.as_bytes());
        }
        // Inside a key a space is only a space.
        v.rename(public, "kept ", public, "docs ").await.unwrap();
        assert_eq!(read_key(&d, "public/docs /d").await, b"other");
    }

    #[tokio::test]
    async fn a_taken_name_is_not_made_again() {
        let dir = tempfile::tempdir().unwrap();
        let (_d, v, public) = two_files(dir.path(), [false, true]).await;
        v.mkdir(public, "lock").await.unwrap();
        for taken in ["lock", "a.txt", "b.txt"] {
            let e = v.mkdir(public, taken).await.unwrap_err();
            assert_eq!(errno(&e), libc_errno::EEXIST, "{taken}");
        }
        // A file of a folder's name would hide the folder.
        assert!(v.create(public, "lock").await.is_err());
        assert!(v.lookup(public, "lock").await.unwrap().is_dir);
    }

    /// Finder keeps parts of a file in `._name`: they are no more visible than
    /// the folder is.
    #[tokio::test]
    async fn a_local_only_file_follows_the_access_to_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let d = Drive::open_local(dir.path());
        let ada = Context::agent("ada", Some("local:lab"));
        let v = Vfs::new(&d, ada.clone(), None, None, &dir.path().join("m")).unwrap();
        let folder = find(&v, "agents/ada").await.unwrap().ino;
        let ino = v.create(folder, "._note").await.unwrap().ino;
        v.write(ino, 0, b"hers").await.unwrap();

        v.set_context(Context::space("local:lab")).await.unwrap();
        let own = find(&v, "spaces/local-lab").await.unwrap().ino;
        for e in [
            v.read(ino, 0, 9).await.map(|_| ()),
            v.getattr(ino).await.map(|_| ()),
            v.lookup(folder, "._note").await.map(|_| ()),
            v.write(ino, 0, b"mine").await.map(|_| ()),
            v.truncate(ino, 0).await.map(|_| ()),
            v.create(folder, "._note").await.map(|_| ()),
            v.rename(folder, "._note", own, "._note").await,
            v.unlink(folder, "._note").await,
        ] {
            assert_eq!(e.unwrap_err().tag(), "forbidden");
        }
        v.set_context(ada).await.unwrap();
        assert_eq!(v.read(ino, 0, 9).await.unwrap().0, b"hers");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_spool_folder_stays_private_after_a_crash() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let d = Drive::open_local(dir.path());
        let state = dir.path().join("m");
        fs::create_dir_all(state.join("spool")).unwrap();
        fs::write(state.join("spool/left"), b"over").unwrap();
        let _v = Vfs::new(&d, Context::user(), None, None, &state).unwrap();
        let mode = fs::metadata(state.join("spool")).unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o700);
    }

    #[tokio::test]
    async fn dirty_files_in_other_dirs_do_not_slow_a_listing() {
        let dir = tempfile::tempdir().unwrap();
        let d = Drive::open_local(dir.path());
        let v = Vfs::new(&d, Context::user(), None, None, &dir.path().join("m")).unwrap();
        let public = find(&v, "public").await.unwrap();
        d.session(Context::user())
            .mkdir("agents/ada/")
            .await
            .unwrap();
        let ada = find(&v, "agents/ada").await.unwrap();
        for name in ["a.md", "b.md", "c.md"] {
            let f = v.create(ada.ino, name).await.unwrap();
            v.write(f.ino, 0, name.as_bytes()).await.unwrap();
        }
        let p = v.create(public.ino, "note.md").await.unwrap();
        v.write(p.ino, 0, b"hello").await.unwrap();
        assert_eq!(v.pending().len(), 4);
        let public_entries = v.readdir(public.ino).await.unwrap();
        assert_eq!(public_entries.len(), 1);
        assert_eq!(public_entries[0].0, "note.md");
        assert_eq!(public_entries[0].1.size, 5);
        let ada_entries = v.readdir(ada.ino).await.unwrap();
        assert_eq!(ada_entries.len(), 3);
        let names: Vec<&str> = ada_entries.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["a.md", "b.md", "c.md"]);
        let root_entries = v.readdir(ROOT).await.unwrap();
        let root_names: Vec<&str> = root_entries.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(root_names, ["agents", "public", "spaces"]);
    }

    #[test]
    fn parent_key_matches_parent_of() {
        for key in ["", "a", "a/b", "a/b/c", "a/b/", "a/", "/"] {
            assert_eq!(
                parent_key(key),
                parent_of(key).as_str(),
                "mismatch for {key:?}"
            );
        }
        assert_eq!(parent_key("a/b/c"), "a/b/");
        assert_eq!(parent_key("top"), "");
        assert_eq!(parent_key("a/b/"), "a/");
        assert_eq!(parent_key(""), "");
    }

    #[tokio::test]
    async fn dirty_attr_returns_none_after_flush() {
        let dir = tempfile::tempdir().unwrap();
        let d = Drive::open_local(dir.path());
        let v = Vfs::new(&d, Context::user(), None, None, &dir.path().join("m")).unwrap();
        let public = find(&v, "public").await.unwrap();
        let f = v.create(public.ino, "data.bin").await.unwrap();
        v.write(f.ino, 0, b"payload").await.unwrap();
        let key = "public/data.bin";
        assert!(v.dirty_attr(key).is_some());
        let attr_before = v.getattr(f.ino).await.unwrap();
        assert_eq!(attr_before.size, 7);
        v.flush(key).await.unwrap();
        assert!(
            v.dirty_attr(key).is_none(),
            "dirty_attr must be None after flush, not Some((0, _))"
        );
        let attr_after = v.getattr(f.ino).await.unwrap();
        assert_eq!(attr_after.size, 7, "uploaded size must be preserved");
    }

    #[tokio::test]
    async fn dirty_attr_returns_none_after_unlink() {
        let dir = tempfile::tempdir().unwrap();
        let d = Drive::open_local(dir.path());
        let v = Vfs::new(&d, Context::user(), None, None, &dir.path().join("m")).unwrap();
        let public = find(&v, "public").await.unwrap();
        let f = v.create(public.ino, "gone.txt").await.unwrap();
        v.write(f.ino, 0, b"content").await.unwrap();
        let key = "public/gone.txt";
        assert!(v.dirty_attr(key).is_some());
        v.unlink(public.ino, "gone.txt").await.unwrap();
        assert!(
            v.dirty_attr(key).is_none(),
            "dirty_attr must be None after unlink"
        );
        assert!(
            v.getattr(f.ino).await.is_err(),
            "getattr must fail after unlink"
        );
    }

    #[tokio::test]
    async fn concurrent_getattr_never_sees_zero_size_during_flush() {
        use std::sync::atomic::AtomicBool;
        let dir = tempfile::tempdir().unwrap();
        let d = Drive::open_local(dir.path());
        let v = Vfs::new(&d, Context::user(), None, None, &dir.path().join("m")).unwrap();
        let public = find(&v, "public").await.unwrap();
        let f = v.create(public.ino, "race.bin").await.unwrap();
        v.write(f.ino, 0, b"non-empty-payload").await.unwrap();
        let key = "public/race.bin";
        let stop = Arc::new(AtomicBool::new(false));
        let saw_zero = Arc::new(AtomicBool::new(false));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let v = v.clone();
                let stop = stop.clone();
                let saw_zero = saw_zero.clone();
                let ino = f.ino;
                tokio::spawn(async move {
                    while !stop.load(Ordering::Relaxed) {
                        if let Ok(attr) = v.getattr(ino).await
                            && attr.size == 0
                        {
                            saw_zero.store(true, Ordering::Relaxed);
                        }
                        tokio::task::yield_now().await;
                    }
                })
            })
            .collect();
        for _ in 0..20 {
            v.flush(key).await.unwrap();
            tokio::task::yield_now().await;
            v.write(f.ino, 0, b"non-empty-payload").await.unwrap();
            tokio::task::yield_now().await;
        }
        stop.store(true, Ordering::Relaxed);
        for h in readers {
            h.await.unwrap();
        }
        assert!(
            !saw_zero.load(Ordering::Relaxed),
            "getattr must never observe size == 0 for a non-empty file during upload completion"
        );
    }
}
