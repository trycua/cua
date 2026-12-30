// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! [`Drive`]: the backend plus grants, access requests and the audit log;
//! [`Session`]: one principal's checked view of it.

use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::acl::{self, Context, Grant, Mode, Principal};
use crate::audit::AuditLog;
use crate::backend::{Backend, Condition, ObjectMeta, VersionInfo, has_version_id};
use crate::fs::FsBackend;
use crate::path::{self, Area};
use crate::{Error, Result, new_id, now_ms, scan};

/// Names the drive keeps for itself (the sync manifest, the lease). No
/// session writes them; sync and lease code goes to the backend directly.
pub const INTERNAL_PREFIX: &str = ".cua-";

/// User presence (Touch ID or passphrase) for decisions that widen access.
pub trait Presence: Send + Sync {
    /// `Ok` only when the user confirmed `reason` just now.
    fn confirm(&self, reason: &str) -> std::result::Result<(), String>;
}

/// A presence that always refuses (no UI can ask).
pub struct NoPresence;

impl Presence for NoPresence {
    fn confirm(&self, _reason: &str) -> std::result::Result<(), String> {
        Err("no presence prompt is available here; approve it in the Cua app".into())
    }
}

/// An agent's (or Space's) request for more access, waiting for the user.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessRequest {
    pub id: String,
    pub principal: String,
    pub prefix: String,
    pub mode: Mode,
    /// The requester's words (shown as unverified).
    pub reason: String,
    pub created_ms: u64,
}

/// One row of a listing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// The key (folders end in `/`).
    pub path: String,
    /// The last component.
    pub name: String,
    pub folder: bool,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub modified_ms: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub etag: String,
    /// What this session may do there (`r` or `rw`).
    pub mode: Mode,
}

/// What changed in the drive (every successful write, restore, copy and
/// delete through a [`Session`]). The change feed listens for these.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Put(ObjectMeta),
    Delete(String),
}

/// Told about every change, after it is stored.
pub trait ChangeSink: Send + Sync {
    fn changed(&self, change: Change);
}

struct Inner {
    backend: std::sync::RwLock<Arc<dyn Backend>>,
    state: PathBuf,
    audit: AuditLog,
    presence: Arc<dyn Presence>,
    sinks: std::sync::RwLock<Vec<Arc<dyn ChangeSink>>>,
}

/// The drive: one per account.
#[derive(Clone)]
pub struct Drive {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Drive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Drive")
            .field("backend", &self.backend().kind())
            .field("state", &self.inner.state)
            .finish()
    }
}

impl Drive {
    /// A drive over `backend`, keeping grants, requests and the audit log
    /// in `state`.
    pub fn new(backend: Arc<dyn Backend>, state: impl Into<PathBuf>) -> Drive {
        let state = state.into();
        Drive {
            inner: Arc::new(Inner {
                audit: AuditLog::new(state.join("audit.jsonl")),
                backend: std::sync::RwLock::new(backend),
                state,
                presence: Arc::new(NoPresence),
                sinks: std::sync::RwLock::new(vec![]),
            }),
        }
    }

    /// The local drive of a cua home: bytes in `<home>/volume/data`, state in
    /// `<home>/volume`.
    pub fn open_local(cua_home: &Path) -> Drive {
        let state = crate::state_dir(cua_home);
        Drive::new(Arc::new(FsBackend::new(state.join("data"))), state)
    }

    /// Uses `presence` for grants and approvals.
    pub fn with_presence(self, presence: Arc<dyn Presence>) -> Drive {
        let i = &self.inner;
        Drive {
            inner: Arc::new(Inner {
                backend: std::sync::RwLock::new(self.backend()),
                state: i.state.clone(),
                audit: i.audit.clone(),
                presence,
                sinks: std::sync::RwLock::new(i.sinks.read().unwrap().clone()),
            }),
        }
    }

    /// The backend serving the drive right now.
    pub fn backend(&self) -> Arc<dyn Backend> {
        self.inner.backend.read().unwrap().clone()
    }

    /// Switches the drive to `backend` live (a storage setting change).
    /// Grants, requests and the audit log stay; they live in the state
    /// directory, not in the store.
    pub fn set_backend(&self, backend: Arc<dyn Backend>) {
        let kind = backend.kind();
        *self.inner.backend.write().unwrap() = backend;
        self.log("user", "storage", "", &format!("backend={kind}"));
    }

    /// Adds a listener for every change made through a session.
    pub fn add_sink(&self, sink: Arc<dyn ChangeSink>) {
        self.inner.sinks.write().unwrap().push(sink);
    }

    pub(crate) fn notify(&self, change: Change) {
        for s in self.inner.sinks.read().unwrap().iter() {
            s.changed(change.clone());
        }
    }

    /// The presence prompt grants and approvals use.
    pub fn presence(&self) -> &Arc<dyn Presence> {
        &self.inner.presence
    }

    pub fn audit(&self) -> &AuditLog {
        &self.inner.audit
    }

    pub fn state_dir(&self) -> &Path {
        &self.inner.state
    }

    /// A checked view for `ctx`.
    pub fn session(&self, ctx: Context) -> Session {
        Session {
            drive: self.clone(),
            ctx,
        }
    }

    /// Deletes the drive's own bookkeeping in the home of `agent`, an
    /// agent that no longer exists: the sync manifest, a lease, folder
    /// markers (every `.cua-` name under `agents/<agent>/`). Its files stay;
    /// once they are deleted the folder is gone, which the reserved names
    /// would otherwise prevent. Returns the keys deleted.
    pub async fn forget_agent_home(&self, agent: &str) -> Result<Vec<String>> {
        let home = crate::path::agent_home(agent)?;
        let b = self.backend();
        let mut gone = vec![];
        for m in b.list(&home).await? {
            let Some(rel) = m.key.strip_prefix(&home) else {
                continue;
            };
            if !is_internal(rel) {
                continue;
            }
            match b.delete(&m.key, Condition::None).await {
                Ok(()) | Err(Error::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
            self.notify(Change::Delete(m.key.clone()));
            gone.push(m.key);
        }
        if !gone.is_empty() {
            self.log("user", "forget_agent_home", &home, &gone.join(", "));
        }
        Ok(gone)
    }

    /// Moves a Space's folder to the one named after its id: everything
    /// under `spaces/<from>/` goes to `spaces/<to>/` (both are Space ids as
    /// [`path::space_folder`] takes them, the second with its uid), the
    /// grants to the old principal move to the new one, and the old
    /// objects are deleted once copied. A file the new folder already has
    /// is left where it is in the old folder, so nothing is overwritten.
    /// Returns how many files moved. Only the daemon calls it, for the
    /// user, once per Space.
    pub async fn migrate_space_folder(&self, from: &str, to: &str) -> Result<usize> {
        let (old, new) = (path::space_folder(from), path::space_folder(to));
        if old == new {
            return Ok(0);
        }
        let b = self.backend();
        let mut moved = 0;
        for m in b.list(&old).await? {
            let Some(rel) = m.key.strip_prefix(&old) else {
                continue;
            };
            let dst = format!("{new}{rel}");
            let internal = is_internal(rel);
            let Some(meta) = move_to_free_name(b.as_ref(), &m.key, &dst).await? else {
                continue;
            };
            self.notify(Change::Put(meta));
            self.notify(Change::Delete(m.key));
            if !internal {
                moved += 1;
            }
        }
        self.rename_space_principal(from, to)?;
        // Grants to other principals on the old folder follow it.
        self.with_json::<Grant, _>("grants.json", |all| {
            for g in all.iter_mut() {
                if let Some(rest) = g.prefix.strip_prefix(&old) {
                    g.prefix = format!("{new}{rest}");
                }
            }
            Ok(())
        })?;
        self.log(
            "user",
            "migrate_space_folder",
            &old,
            &format!("to {new}, {moved} files"),
        );
        Ok(moved)
    }

    pub(crate) fn log(&self, principal: &str, action: &str, path: &str, detail: &str) {
        if let Err(e) = self.inner.audit.append(principal, action, path, detail) {
            // The audit log failing must be loud, but a read should not fail
            // because of it; writes check it themselves.
            eprintln!("cua-volume: audit append failed: {e}");
        }
    }

    fn with_json<T, R>(&self, file: &str, f: impl FnOnce(&mut Vec<T>) -> Result<R>) -> Result<R>
    where
        T: Serialize + for<'de> Deserialize<'de>,
    {
        let path = self.inner.state.join(file);
        cua_home::guard_write(&path)?;
        crate::create_private_dir(&self.inner.state)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_extension("lock"))?;
        lock.lock()?;
        let mut items: Vec<T> = match fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(e) => return Err(e.into()),
        };
        let r = f(&mut items)?;
        cua_home::write_private(&path, &serde_json::to_vec_pretty(&items)?)?;
        Ok(r)
    }

    fn read_json<T: for<'de> Deserialize<'de>>(&self, file: &str) -> Result<Vec<T>> {
        match fs::read(self.inner.state.join(file)) {
            Ok(b) => Ok(serde_json::from_slice(&b)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(e.into()),
        }
    }

    /// Every grant (live, expired and revoked).
    pub fn grants(&self) -> Result<Vec<Grant>> {
        self.read_json("grants.json")
    }

    /// Grants `principal` `mode` on `prefix` (the user, with presence).
    pub fn grant(
        &self,
        principal: &str,
        prefix: &str,
        mode: Mode,
        expires_ms: Option<u64>,
        note: &str,
    ) -> Result<Grant> {
        let (who, key) = self.confirm_grant(principal, prefix, mode, expires_ms)?;
        self.store_grant(who, key, mode, expires_ms, note)
    }

    /// Asks the user, who is there, for a grant. Nothing is granted yet.
    fn confirm_grant(
        &self,
        principal: &str,
        prefix: &str,
        mode: Mode,
        expires_ms: Option<u64>,
    ) -> Result<(Principal, String)> {
        let (who, key) = acl::validate_grant(principal, prefix, mode)?;
        let reason = format!(
            "Let {} {} {}{}",
            who.id(),
            if mode == Mode::ReadWrite {
                "read and write"
            } else {
                "read"
            },
            if key.is_empty() {
                "the whole drive"
            } else {
                &key
            },
            if expires_ms.is_some() {
                " for a limited time"
            } else {
                ""
            }
        );
        self.inner
            .presence
            .confirm(&reason)
            .map_err(Error::NotConfirmed)?;
        Ok((who, key))
    }

    /// A grant the daemon makes by itself while it moves an existing Space
    /// to a newer layout, so that what the Space could reach before it
    /// still works: no presence prompt, and it must only keep access, never
    /// widen it. It is audited like any grant, with its note.
    pub fn grant_migrated(
        &self,
        principal: &str,
        prefix: &str,
        mode: Mode,
        note: &str,
    ) -> Result<Grant> {
        let (who, key) = acl::validate_grant(principal, prefix, mode)?;
        if let Some(g) = self.grants()?.into_iter().find(|g| {
            g.principal == who.id()
                && g.prefix == key
                && g.mode.allows(mode)
                && !g.revoked
                && g.note == note
        }) {
            return Ok(g);
        }
        self.store_grant(who, key, mode, None, note)
    }

    /// Renames the principal of every grant `space:<from>` to
    /// `space:<to>` (a Space's folder name gained its id). Returns how many.
    pub fn rename_space_principal(&self, from: &str, to: &str) -> Result<usize> {
        let (from, to) = (
            Principal::Space(from.into()).id(),
            Principal::Space(to.into()).id(),
        );
        let n = self.with_json::<Grant, _>("grants.json", |all| {
            let mut n = 0;
            for g in all.iter_mut().filter(|g| g.principal == from) {
                g.principal = to.clone();
                n += 1;
            }
            Ok(n)
        })?;
        if n > 0 {
            self.log("user", "rename_principal", "", &format!("{from} -> {to}"));
        }
        Ok(n)
    }

    fn store_grant(
        &self,
        who: Principal,
        key: String,
        mode: Mode,
        expires_ms: Option<u64>,
        note: &str,
    ) -> Result<Grant> {
        let grant = Grant {
            id: new_id(),
            principal: who.id(),
            prefix: key.clone(),
            mode,
            created_ms: now_ms(),
            expires_ms,
            revoked: false,
            note: note.chars().take(200).collect(),
        };
        let g = grant.clone();
        self.with_json::<Grant, _>("grants.json", move |all| {
            all.push(g);
            Ok(())
        })?;
        self.log(
            "user",
            "grant",
            &key,
            &format!("{} {} id={}", grant.principal, mode.as_str(), grant.id),
        );
        Ok(grant)
    }

    /// Revokes a grant (no presence: it only narrows access).
    pub fn revoke(&self, id: &str) -> Result<Grant> {
        let g = self.with_json::<Grant, _>("grants.json", |all| {
            let g = all
                .iter_mut()
                .find(|g| g.id == id)
                .ok_or_else(|| Error::NotFound(format!("grant {id}")))?;
            g.revoked = true;
            Ok(g.clone())
        })?;
        self.log(
            "user",
            "revoke",
            &g.prefix,
            &format!("{} id={id}", g.principal),
        );
        Ok(g)
    }

    /// Access requests waiting for the user.
    pub fn requests(&self) -> Result<Vec<AccessRequest>> {
        self.read_json("requests.json")
    }

    /// Files a request for more access by `ctx` (never grants anything).
    pub fn request_access(
        &self,
        ctx: &Context,
        prefix: &str,
        mode: Mode,
        reason: &str,
    ) -> Result<AccessRequest> {
        let (who, key) = acl::validate_grant(&ctx.principal.id(), prefix, mode)?;
        let req = AccessRequest {
            id: new_id(),
            principal: who.id(),
            prefix: key.clone(),
            mode,
            reason: reason.chars().take(300).collect(),
            created_ms: now_ms(),
        };
        let r = req.clone();
        self.with_json::<AccessRequest, _>("requests.json", move |all| {
            if all.iter().filter(|x| x.principal == r.principal).count() >= 8 {
                return Err(Error::Invalid(
                    "this principal already has 8 requests waiting".into(),
                ));
            }
            all.push(r);
            Ok(())
        })?;
        self.log(
            &req.principal,
            "request",
            &key,
            &format!("{} id={}", mode.as_str(), req.id),
        );
        Ok(req)
    }

    /// Approves a request (the user, with presence): it becomes a grant. One
    /// that was declined or approved while the user was asked does not.
    pub fn approve(&self, request_id: &str, expires_ms: Option<u64>) -> Result<Grant> {
        let req = self
            .requests()?
            .into_iter()
            .find(|r| r.id == request_id)
            .ok_or_else(|| Error::NotFound(format!("request {request_id}")))?;
        let (who, key) = self.confirm_grant(&req.principal, &req.prefix, req.mode, expires_ms)?;
        let g = self.with_json::<AccessRequest, _>("requests.json", |all| {
            let i = all
                .iter()
                .position(|r| r.id == request_id)
                .ok_or_else(|| Error::NotFound(format!("request {request_id}")))?;
            all.remove(i);
            self.store_grant(who, key, req.mode, expires_ms, &req.reason)
        })?;
        self.log(
            "user",
            "approve",
            &req.prefix,
            &format!("request={request_id} grant={}", g.id),
        );
        Ok(g)
    }

    /// Declines a request.
    pub fn deny(&self, request_id: &str) -> Result<()> {
        let req = self.with_json::<AccessRequest, _>("requests.json", |all| {
            let i = all
                .iter()
                .position(|r| r.id == request_id)
                .ok_or_else(|| Error::NotFound(format!("request {request_id}")))?;
            Ok(all.remove(i))
        })?;
        self.log(
            "user",
            "deny",
            &req.prefix,
            &format!("request={request_id} {}", req.principal),
        );
        Ok(())
    }

    /// The grants that count now.
    pub(crate) fn live_grants(&self) -> Vec<Grant> {
        let now = now_ms();
        self.grants()
            .unwrap_or_default()
            .into_iter()
            .filter(|g| g.is_live(now))
            .collect()
    }
}

/// Moves `key` to `dst` unless something is there, following a write that
/// lands on `key` meanwhile. `None`: `dst` is taken, or `key` is gone.
async fn move_to_free_name(b: &dyn Backend, key: &str, dst: &str) -> Result<Option<ObjectMeta>> {
    const TRIES: usize = 16;
    let mut copied: Option<ObjectMeta> = None;
    for _ in 0..TRIES {
        let Some(src) = b.head(key).await? else {
            return Ok(copied);
        };
        let cond = match &copied {
            None => Condition::IfNoneMatch,
            Some(m) => Condition::IfMatch(m.etag.clone()),
        };
        let meta = match b.copy_version(&src, dst, cond).await {
            Ok(meta) => meta,
            Err(Error::Precondition(_)) => {
                let there = b.head(dst).await?.map(|m| m.etag);
                if there.is_some() && there != copied.as_ref().map(|m| m.etag.clone()) {
                    return Ok(copied);
                }
                continue;
            }
            Err(e) => return Err(e),
        };
        match b.delete(key, Condition::IfMatch(src.etag)).await {
            Ok(()) | Err(Error::NotFound(_)) => return Ok(Some(meta)),
            Err(Error::Precondition(_)) => copied = Some(meta),
            Err(e) => return Err(e),
        }
    }
    Err(Error::Backend(format!("{key} keeps changing")))
}

/// A blocking reader over a version's ranges (for the streaming scanner).
struct RangeReader {
    backend: Arc<dyn Backend>,
    key: String,
    version: String,
    size: u64,
    pos: u64,
    handle: tokio::runtime::Handle,
}

impl std::io::Read for RangeReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.size || buf.is_empty() {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(self.size - self.pos).min(8 << 20);
        let bytes = self
            .handle
            .block_on(
                self.backend
                    .get_range(&self.key, &self.version, self.pos, want),
            )
            .map_err(std::io::Error::other)?;
        let n = bytes.len();
        if n == 0 {
            // Not the end: the rest would go unscanned.
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        buf[..n].copy_from_slice(&bytes);
        self.pos += n as u64;
        Ok(n)
    }
}

/// The bytes a scan passed, in a file of the drive's own: what goes into an
/// agent home is what was scanned, whatever happens to the source meanwhile.
/// Elsewhere, bytes on their way through this machine.
struct Scanned(PathBuf);

impl Drop for Scanned {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

impl Scanned {
    /// Copies `source` to a new private file in `dir`, scanning each byte on
    /// its way. The copy ends at what the scanner finds.
    async fn take(
        dir: PathBuf,
        source: impl std::io::Read + Send + 'static,
    ) -> Result<(Scanned, Option<scan::Finding>)> {
        Self::spool(dir, source, |tee| scan::scan_reader(tee)).await
    }

    /// Copies all of `source` to a new private file in `dir`, unscanned.
    async fn take_unscanned(
        dir: PathBuf,
        source: impl std::io::Read + Send + 'static,
    ) -> Result<Scanned> {
        let all = |tee: &mut dyn std::io::Read| {
            let mut chunk = vec![0u8; 4 << 20];
            while tee.read(&mut chunk)? != 0 {}
            Ok(None)
        };
        Ok(Self::spool(dir, source, all).await?.0)
    }

    /// Copies what `read` reads of `source` to a new private file in `dir`.
    async fn spool(
        dir: PathBuf,
        source: impl std::io::Read + Send + 'static,
        read: impl FnOnce(&mut dyn std::io::Read) -> std::io::Result<Option<scan::Finding>>
        + Send
        + 'static,
    ) -> Result<(Scanned, Option<scan::Finding>)> {
        blocking_scan(move || {
            fs::create_dir_all(&dir)?;
            forget_abandoned(&dir);
            let path = dir.join(new_id());
            cua_home::guard_write(&path)?;
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                opts.mode(0o600);
            }
            let out = opts.open(&path)?;
            let taken = Scanned(path);
            let found = read(&mut Tee { source, out })?;
            Ok((taken, found))
        })
        .await
    }
}

/// Removes the files in `dir` nobody has written to for a day: what a process
/// that died during a [`Scanned::take`], or a fetch nobody finished, left
/// behind.
pub(crate) fn forget_abandoned(dir: &Path) {
    const ABANDONED: std::time::Duration = std::time::Duration::from_secs(24 * 3600);
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let age = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok());
        if age.is_some_and(|a| a > ABANDONED) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Reads from `source`, writing what it read to `out`.
struct Tee<R> {
    source: R,
    out: fs::File,
}

impl<R: std::io::Read> std::io::Read for Tee<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::io::Write as _;
        let n = self.source.read(buf)?;
        self.out.write_all(&buf[..n])?;
        Ok(n)
    }
}

async fn blocking_scan<T: Send + 'static>(
    f: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Error::Backend(e.to_string()))?
}

/// One principal's checked view of the drive.
#[derive(Clone, Debug)]
pub struct Session {
    drive: Drive,
    ctx: Context,
}

/// Whether any component of `key` is one of the drive's own names (the
/// sync manifest, a lease, a folder marker, the change feed).
pub fn is_internal(key: &str) -> bool {
    key.split('/').any(is_internal_name)
}

/// Whether one component is one of the drive's own names, in any spelling a
/// filesystem may resolve to it ([`path::fold_component`]).
pub fn is_internal_name(name: &str) -> bool {
    path::fold_component(name).starts_with(INTERNAL_PREFIX)
}

/// The marker object that keeps an empty folder (made with
/// [`Session::mkdir`]) in a store that has no folders.
pub const FOLDER_MARKER: &str = ".cua-keep";

/// Whether `key` is an object that other tools (a cloud provider's console)
/// keep in a bucket to show an empty folder: the folder's own key. It is no
/// file, and has no name to list.
pub(crate) fn is_placeholder(key: &str) -> bool {
    key.is_empty() || key.ends_with('/')
}

impl Session {
    pub fn context(&self) -> &Context {
        &self.ctx
    }

    pub fn drive(&self) -> &Drive {
        &self.drive
    }

    fn who(&self) -> String {
        self.ctx.principal.id()
    }

    fn quiet(&self) -> bool {
        self.ctx.principal == Principal::User
    }

    /// The access this session has on `path`.
    pub fn mode(&self, path: &str) -> Result<Option<Mode>> {
        let key = path::normalize(path)?;
        Ok(acl::effective_mode(
            &self.ctx,
            &key,
            &self.drive.live_grants(),
            now_ms(),
        ))
    }

    /// Whether this session can see into `folder` (a folder key), as
    /// [`Session::ls`] judges it.
    pub(crate) fn sees_folder(&self, folder: &str) -> bool {
        acl::can_traverse(&self.ctx, folder, &self.drive.live_grants(), now_ms())
    }

    fn require(&self, key: &str, want: Mode, what: &str) -> Result<()> {
        let have = acl::effective_mode(&self.ctx, key, &self.drive.live_grants(), now_ms());
        if have.is_some_and(|m| m.allows(want)) {
            return Ok(());
        }
        self.drive.log(&self.who(), "denied", key, what);
        Err(Error::Forbidden(format!(
            "{} may not {what} {key}{}",
            self.who(),
            match have {
                Some(Mode::Read) => " (read-only)",
                _ => "",
            }
        )))
    }

    /// [`Session::require`] write access on every one of `keys`: a folder's
    /// own access does not speak for the read-only folders inside it.
    pub(crate) fn require_write_all<'a>(
        &self,
        keys: impl IntoIterator<Item = &'a str>,
        what: &str,
    ) -> Result<()> {
        let grants = self.drive.live_grants();
        let now = now_ms();
        for key in keys {
            let have = acl::effective_mode(&self.ctx, key, &grants, now);
            if !have.is_some_and(|m| m.allows(Mode::ReadWrite)) {
                return self.require(key, Mode::ReadWrite, what);
            }
        }
        Ok(())
    }

    /// The immediate children of folder `path` this session can see.
    pub async fn ls(&self, path: &str) -> Result<Vec<Entry>> {
        let folder = path::folder(path)?;
        let grants = self.drive.live_grants();
        let now = now_ms();
        if !acl::can_traverse(&self.ctx, &folder, &grants, now) {
            self.drive.log(&self.who(), "denied", &folder, "list");
            return Err(Error::Forbidden(format!(
                "{} may not list {folder}",
                self.who()
            )));
        }
        let mut files = vec![];
        let mut folders = std::collections::BTreeSet::new();
        let (objects, subfolders) = self.drive.backend().list_dir(&folder).await?;
        for f in subfolders {
            if !is_internal(&f) {
                folders.insert(f);
            }
        }
        for m in objects {
            if is_internal(&m.key) {
                continue;
            }
            let rest = path::below(&m.key, &folder);
            if rest.is_empty() {
                continue; // The folder's own placeholder.
            }
            if let Some(mode) = acl::effective_mode(&self.ctx, &m.key, &grants, now) {
                files.push(Entry {
                    name: rest.to_string(),
                    path: m.key.clone(),
                    folder: false,
                    size: m.size,
                    modified_ms: m.modified_ms,
                    etag: m.etag,
                    mode,
                });
            }
        }
        // The areas this session always has, even while empty.
        let mut own = vec![];
        // The folders this Space mounted, even while empty.
        own.extend(self.ctx.mounts.iter().map(|m| m.prefix.clone()));
        if self.ctx.principal == Principal::User {
            own.extend([
                path::PUBLIC.to_string(),
                path::AGENTS.into(),
                path::SPACES.into(),
            ]);
        } else {
            if let Principal::Agent(a) = &self.ctx.principal {
                own.push(format!("{}{a}/", path::AGENTS));
            }
            if let Some(s) = self.ctx.space.as_ref().filter(|_| self.ctx.own_folder) {
                own.push(path::space_folder(s));
            }
            // A grant for public/ shows it even while it is empty.
            if acl::effective_mode(&self.ctx, path::PUBLIC, &grants, now).is_some() {
                own.push(path::PUBLIC.to_string());
            }
        }
        for o in own {
            if let Some(rest) = o.strip_prefix(&folder)
                && !rest.is_empty()
            {
                let child = rest.split('/').next().unwrap_or("");
                folders.insert(format!("{folder}{child}/"));
            }
        }
        let mut out = vec![];
        for f in folders {
            if !acl::can_traverse(&self.ctx, &f, &grants, now) {
                continue;
            }
            let mode = acl::effective_mode(&self.ctx, &f, &grants, now).unwrap_or(Mode::Read);
            out.push(Entry {
                name: f[folder.len()..].trim_end_matches('/').to_string(),
                path: f,
                folder: true,
                size: 0,
                modified_ms: 0,
                etag: String::new(),
                mode,
            });
        }
        out.extend(files);
        Ok(out)
    }

    /// Every readable file under folder `path` (recursive), without the
    /// drive's internal files.
    pub async fn walk(&self, path: &str) -> Result<Vec<ObjectMeta>> {
        let folder = path::folder(path)?;
        let grants = self.drive.live_grants();
        let now = now_ms();
        if !acl::can_traverse(&self.ctx, &folder, &grants, now) {
            self.drive.log(&self.who(), "denied", &folder, "list");
            return Err(Error::Forbidden(format!(
                "{} may not list {folder}",
                self.who()
            )));
        }
        Ok(self
            .drive
            .backend()
            .list(&folder)
            .await?
            .into_iter()
            .filter(|m| !is_internal(&m.key) && !is_placeholder(&m.key))
            .filter(|m| acl::effective_mode(&self.ctx, &m.key, &grants, now).is_some())
            .collect())
    }

    fn file_key(path: &str) -> Result<String> {
        let key = path::normalize(path)?;
        if key.is_empty() || key.ends_with('/') {
            return Err(Error::Invalid(format!("{path:?} is a folder, not a file")));
        }
        Ok(key)
    }

    /// Reads a file (or one of its versions).
    pub async fn read(&self, path: &str, version: Option<&str>) -> Result<(Vec<u8>, ObjectMeta)> {
        self.read_logged(path, version, true).await
    }

    /// A read checked like [`Session::read`], logged or not (a sync logs
    /// one summary line instead of one per file).
    pub(crate) async fn read_logged(
        &self,
        path: &str,
        version: Option<&str>,
        log: bool,
    ) -> Result<(Vec<u8>, ObjectMeta)> {
        let key = Self::file_key(path)?;
        self.require(&key, Mode::Read, "read")?;
        let r = self.drive.backend().get(&key, version).await?;
        if log && !self.quiet() {
            self.drive.log(&self.who(), "read", &key, "");
        }
        Ok(r)
    }

    fn scan_or_block(&self, key: &str, bytes: &[u8]) -> Result<()> {
        if !matches!(path::area(key), Area::Agent(_)) {
            return Ok(());
        }
        self.block(key, scan::scan(bytes).into_iter().next())
    }

    /// Refuses the write of `key` when the scanner `found` something.
    fn block(&self, key: &str, found: Option<scan::Finding>) -> Result<()> {
        let Some(f) = found else {
            return Ok(());
        };
        self.drive.log(
            &self.who(),
            "secret_blocked",
            key,
            &format!("{} on line {}", f.kind, f.line),
        );
        Err(Error::SecretDetected {
            path: key.to_string(),
            kind: f.kind.into(),
            line: f.line,
        })
    }

    /// Where [`Scanned`] keeps its files.
    fn scan_dir(&self) -> PathBuf {
        self.drive.inner.state.join("scanning")
    }

    /// Refuses `key` as a new name when a machine sharing the drive could
    /// not hold it ([`path::check_portable`]). A file that already has such
    /// a name can still be written.
    pub(crate) async fn check_new_name(&self, key: &str) -> Result<()> {
        match path::check_portable(key) {
            Err(e) if self.drive.backend().head(key).await?.is_none() => Err(e),
            _ => Ok(()),
        }
    }

    /// Writes a file. `cond` makes it create-only or compare-and-swap.
    pub async fn write(&self, path: &str, bytes: Vec<u8>, cond: Condition) -> Result<ObjectMeta> {
        self.write_logged(path, bytes, cond, true).await
    }

    /// A write checked like [`Session::write`] (access and the secret
    /// scanner always apply), logged or not.
    pub(crate) async fn write_logged(
        &self,
        path: &str,
        bytes: Vec<u8>,
        cond: Condition,
        log: bool,
    ) -> Result<ObjectMeta> {
        let key = Self::file_key(path)?;
        if is_internal(&key) {
            return Err(Error::Invalid(format!(
                "names starting with {INTERNAL_PREFIX} are reserved"
            )));
        }
        self.require(&key, Mode::ReadWrite, "write")?;
        self.check_new_name(&key).await?;
        self.scan_or_block(&key, &bytes)?;
        let m = self.drive.backend().put(&key, bytes, cond).await?;
        if log && !self.quiet() {
            self.drive
                .log(&self.who(), "write", &key, &format!("{} bytes", m.size));
        }
        self.drive.notify(Change::Put(m.clone()));
        Ok(m)
    }

    /// Checks a batch of writes like [`Session::write`] (access, reserved
    /// names, the secret scanner) and writes the ones that pass in one
    /// backend call. Returns the files kept out for a secret in them or for
    /// their name: `(path, why)`.
    pub(crate) async fn write_many_quiet(
        &self,
        items: Vec<(String, Vec<u8>)>,
    ) -> Result<(Vec<ObjectMeta>, Vec<(String, String)>)> {
        let mut ok = vec![];
        let mut blocked = vec![];
        for (path, bytes) in items {
            let key = Self::file_key(&path)?;
            if is_internal(&key) {
                return Err(Error::Invalid(format!(
                    "names starting with {INTERNAL_PREFIX} are reserved"
                )));
            }
            self.require(&key, Mode::ReadWrite, "write")?;
            match self.check_new_name(&key).await {
                Ok(()) => {}
                Err(e @ Error::Invalid(_)) => {
                    blocked.push((path, e.to_string()));
                    continue;
                }
                Err(e) => return Err(e),
            }
            match self.scan_or_block(&key, &bytes) {
                Ok(()) => ok.push((key, bytes)),
                Err(Error::SecretDetected { kind, .. }) => blocked.push((path, kind)),
                Err(e) => return Err(e),
            }
        }
        let written = self.drive.backend().put_many(ok).await?;
        for m in &written {
            self.drive.notify(Change::Put(m.clone()));
        }
        Ok((written, blocked))
    }

    /// Deletes a file that was renamed, if it still is what was copied
    /// (`etag`). One that another writer has put there since is a new file of
    /// that name, as if it was written after the rename, and stays.
    pub(crate) async fn delete_moved(&self, key: &str, etag: &str) -> Result<()> {
        let backend = self.drive.backend();
        let cond = if !backend.keeps_both() {
            Condition::IfMatch(etag.to_string())
        } else if backend.head(key).await?.is_some_and(|m| m.etag != etag) {
            tracing::info!(key, "drive: written again during its rename: kept");
            return Ok(());
        } else {
            // Such a store takes no conditions while it is cut off.
            Condition::None
        };
        match self.delete(key, cond).await {
            Err(Error::Precondition(_)) => {
                tracing::info!(key, "drive: written again during its rename: kept");
                Ok(())
            }
            Err(Error::NotFound(_)) => Ok(()),
            r => r,
        }
    }

    /// Deletes a file (a delete marker: its history stays).
    pub async fn delete(&self, path: &str, cond: Condition) -> Result<()> {
        let key = Self::file_key(path)?;
        if is_internal(&key) {
            return Err(Error::Invalid(format!(
                "names starting with {INTERNAL_PREFIX} are reserved"
            )));
        }
        self.require(&key, Mode::ReadWrite, "delete")?;
        self.drive.backend().delete(&key, cond).await?;
        self.drive.log(&self.who(), "delete", &key, "");
        self.drive.notify(Change::Delete(key));
        Ok(())
    }

    /// A file's history, newest first.
    pub async fn history(&self, path: &str) -> Result<Vec<VersionInfo>> {
        let key = Self::file_key(path)?;
        self.require(&key, Mode::Read, "read")?;
        self.drive.backend().versions(&key).await
    }

    /// Makes `version` the current content again (a new version).
    pub async fn restore(&self, path: &str, version: &str) -> Result<ObjectMeta> {
        let key = Self::file_key(path)?;
        if is_internal(&key) {
            return Err(Error::Invalid(format!(
                "names starting with {INTERNAL_PREFIX} are reserved"
            )));
        }
        self.require(&key, Mode::ReadWrite, "restore")?;
        let backend = self.drive.backend();
        let versions = backend.versions(&key).await?;
        let found = versions.iter().find(|v| v.version == version && !v.deleted);
        let Some(info) = found else {
            // The store says what is wrong with it.
            let asked = backend.get_range(&key, version, 0, 1).await;
            return Err(asked
                .err()
                .unwrap_or_else(|| Error::NotFound(format!("{key} version {version}"))));
        };
        // The file may be larger than this machine's memory: it passes
        // through the disk.
        let source: Box<dyn std::io::Read + Send> = if has_version_id(version) {
            Box::new(RangeReader {
                backend: backend.clone(),
                key: key.clone(),
                version: version.to_string(),
                size: info.size,
                pos: 0,
                handle: tokio::runtime::Handle::current(),
            })
        } else if info.latest {
            // All a store without versions has: it is the content already.
            let head = backend.head(&key).await?;
            return head.ok_or(Error::NotFound(key));
        } else {
            // From before the bucket kept versions: it cannot be read in
            // ranges, which name no version then.
            let (bytes, _) = backend.get(&key, Some(version)).await?;
            Box::new(std::io::Cursor::new(bytes))
        };
        let scanned = if matches!(path::area(&key), Area::Agent(_)) {
            let (scanned, secret) = Scanned::take(self.scan_dir(), source).await?;
            self.block(&key, secret)?;
            scanned
        } else {
            Scanned::take_unscanned(self.scan_dir(), source).await?
        };
        let m = backend.put_file(&key, &scanned.0, Condition::None).await?;
        self.drive
            .log(&self.who(), "restore", &key, &format!("from={version}"));
        self.drive.notify(Change::Put(m.clone()));
        Ok(m)
    }

    /// Checks read access to a file and returns the metadata of the version
    /// a streaming reader should pin (the current one, or `version`). One
    /// audit line per open, not per block.
    pub async fn open(&self, path: &str, version: Option<&str>) -> Result<ObjectMeta> {
        let key = Self::file_key(path)?;
        if is_internal(&key) {
            return Err(Error::NotFound(key));
        }
        self.require(&key, Mode::Read, "read")?;
        let backend = self.drive.backend();
        let meta = match version {
            None => backend
                .head(&key)
                .await?
                .ok_or_else(|| Error::NotFound(key.clone()))?,
            Some(v) => {
                let info = backend
                    .versions(&key)
                    .await?
                    .into_iter()
                    .find(|x| x.version == v && !x.deleted)
                    .ok_or_else(|| Error::NotFound(format!("{key} version {v}")))?;
                ObjectMeta {
                    key: key.clone(),
                    size: info.size,
                    etag: String::new(),
                    version: info.version,
                    modified_ms: info.modified_ms,
                }
            }
        };
        if !self.quiet() {
            self.drive.log(&self.who(), "read", &key, "open");
        }
        Ok(meta)
    }

    /// Writes a file from a local path of any size (a multipart upload on
    /// S3), with the same checks as [`Session::write`]: access, reserved
    /// names, and the secret scanner (streamed) under `agents/`.
    pub async fn write_file(
        &self,
        path: &str,
        local: &Path,
        cond: Condition,
    ) -> Result<ObjectMeta> {
        let key = Self::file_key(path)?;
        if is_internal(&key) {
            return Err(Error::Invalid(format!(
                "names starting with {INTERNAL_PREFIX} are reserved"
            )));
        }
        self.require(&key, Mode::ReadWrite, "write")?;
        self.check_new_name(&key).await?;
        let backend = self.drive.backend();
        let m = if matches!(path::area(&key), Area::Agent(_)) {
            // `local` may be a file an agent has open.
            let (scanned, found) = Scanned::take(self.scan_dir(), fs::File::open(local)?).await?;
            self.block(&key, found)?;
            backend.put_file(&key, &scanned.0, cond).await?
        } else {
            backend.put_file(&key, local, cond).await?
        };
        if !self.quiet() {
            self.drive
                .log(&self.who(), "write", &key, &format!("{} bytes", m.size));
        }
        self.drive.notify(Change::Put(m.clone()));
        Ok(m)
    }

    /// Makes an (empty) folder visible: stores the folder marker.
    pub async fn mkdir(&self, path: &str) -> Result<String> {
        let folder = path::folder(path)?;
        self.put_marker(&folder, vec![], Condition::None).await?;
        Ok(folder)
    }

    /// [`Session::mkdir`] for a folder that is not there: of several callers
    /// one makes it, where the store can tell (one that is cut off from the
    /// others takes no conditions).
    pub(crate) async fn mkdir_new(&self, path: &str) -> Result<()> {
        let cond = if self.drive.backend().keeps_both() {
            Condition::None
        } else {
            Condition::IfNoneMatch
        };
        self.put_marker(&path::folder(path)?, vec![], cond).await?;
        Ok(())
    }

    /// [`Session::mkdir`] only if the folder has no marker yet: of several
    /// callers one gets it. The marker's content is this claim's own, so its
    /// etag tells it from one another [`Session::mkdir`] put there since
    /// (see [`Session::release_folder`]).
    pub(crate) async fn claim_folder(&self, path: &str) -> Result<ObjectMeta> {
        let folder = path::folder(path)?;
        let claim = crate::new_id().into_bytes();
        self.put_marker(&folder, claim, Condition::IfNoneMatch)
            .await
    }

    /// Takes back a folder marker this session put at `marker`.
    pub(crate) async fn release_folder(&self, marker: &str, cond: Condition) -> Result<()> {
        self.require(marker, Mode::ReadWrite, "delete")?;
        self.drive.backend().delete(marker, cond).await?;
        self.drive.notify(Change::Delete(marker.to_string()));
        Ok(())
    }

    async fn put_marker(&self, folder: &str, body: Vec<u8>, cond: Condition) -> Result<ObjectMeta> {
        if folder.is_empty() {
            return Err(Error::Invalid("the root always exists".into()));
        }
        if is_internal(folder) {
            return Err(Error::Invalid(format!(
                "names starting with {INTERNAL_PREFIX} are reserved"
            )));
        }
        let marker = format!("{folder}{FOLDER_MARKER}");
        self.require(&marker, Mode::ReadWrite, "write")?;
        self.check_new_name(&marker).await?;
        let m = self.drive.backend().put(&marker, body, cond).await?;
        if !self.quiet() {
            self.drive.log(&self.who(), "mkdir", folder, "");
        }
        self.drive.notify(Change::Put(m.clone()));
        Ok(m)
    }

    /// Removes an empty folder's marker (a folder with files keeps
    /// existing while they do).
    pub async fn rmdir(&self, path: &str) -> Result<()> {
        let folder = path::folder(path)?;
        if is_internal(&folder) {
            return Err(Error::Invalid(format!(
                "names starting with {INTERNAL_PREFIX} are reserved"
            )));
        }
        // First: whether a folder is empty is not for everyone to know.
        let marker = format!("{folder}{FOLDER_MARKER}");
        self.require(&marker, Mode::ReadWrite, "delete")?;
        let (files, folders) = self.drive.backend().list_dir(&folder).await?;
        let (own, files): (Vec<_>, Vec<_>) = files.into_iter().partition(|m| m.key == folder);
        let visible = files.iter().filter(|m| !is_internal(&m.key)).count()
            + folders.iter().filter(|f| !is_internal(f)).count();
        if visible > 0 {
            return Err(Error::Precondition(format!("{folder} is not empty")));
        }
        for key in own.iter().map(|m| &m.key).chain([&marker]) {
            match self.drive.backend().delete(key, Condition::None).await {
                Ok(()) | Err(Error::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        self.drive.notify(Change::Delete(marker));
        Ok(())
    }

    /// Deletes every file under folder `path` (delete markers: history
    /// stays) and its folder markers. Returns how many files went. The
    /// session needs write access to the folder and to everything in it, or
    /// nothing is deleted; the root and the area folders are refused.
    pub async fn remove_tree(&self, path: &str) -> Result<usize> {
        let folder = path::folder(path)?;
        if is_internal(&folder) {
            return Err(Error::Invalid(format!(
                "names starting with {INTERNAL_PREFIX} are reserved"
            )));
        }
        // In any spelling: on a disk that ignores case `Public/` is `public/`.
        let areas = [path::PUBLIC, path::VOLUMES, path::AGENTS, path::SPACES];
        let fold = format!("{}/", path::fold_component(folder.trim_end_matches('/')));
        if folder.is_empty() || areas.contains(&fold.as_str()) {
            return Err(Error::Invalid(format!(
                "{folder:?} is not a folder to remove"
            )));
        }
        self.require(&folder, Mode::ReadWrite, "delete")?;
        let backend = self.drive.backend();
        let mut files = 0;
        let objects = backend.list(&folder).await?;
        self.require_write_all(objects.iter().map(|m| m.key.as_str()), "delete")?;
        for m in objects {
            let internal = is_internal(&m.key);
            match backend.delete(&m.key, Condition::None).await {
                Ok(()) | Err(Error::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
            if !internal {
                files += 1;
            }
            self.drive.notify(Change::Delete(m.key));
        }
        self.drive
            .log(&self.who(), "delete", &folder, &format!("{files} files"));
        Ok(files)
    }

    /// Copies a file inside the drive (a server-side copy on S3). The
    /// secret scanner runs on the source when the copy lands in an agent
    /// home it was not already in, and what it scanned is what is copied.
    pub async fn copy(&self, from: &str, to: &str) -> Result<ObjectMeta> {
        self.copy_checked(from, to, false).await
    }

    /// [`Session::copy`] only if nothing is at `to`.
    pub async fn copy_new(&self, from: &str, to: &str) -> Result<ObjectMeta> {
        self.copy_checked(from, to, true).await
    }

    async fn copy_checked(&self, from: &str, to: &str, only_new: bool) -> Result<ObjectMeta> {
        let src = Self::file_key(from)?;
        let dst = Self::file_key(to)?;
        if is_internal(&src) || is_internal(&dst) {
            return Err(Error::Invalid(format!(
                "names starting with {INTERNAL_PREFIX} are reserved"
            )));
        }
        self.require(&src, Mode::Read, "read")?;
        self.require(&dst, Mode::ReadWrite, "write")?;
        self.check_new_name(&dst).await?;
        let backend = self.drive.backend();
        let cond = if only_new {
            Condition::IfNoneMatch
        } else {
            Condition::None
        };
        let meta = backend
            .head(&src)
            .await?
            .ok_or_else(|| Error::NotFound(src.clone()))?;
        let scan = match path::area(&dst) {
            Area::Agent(a) => path::area(&src) != Area::Agent(a),
            _ => false,
        };
        let m = if scan {
            let reader = RangeReader {
                backend: backend.clone(),
                key: src.clone(),
                version: meta.version.clone(),
                size: meta.size,
                pos: 0,
                handle: tokio::runtime::Handle::current(),
            };
            if has_version_id(&meta.version) {
                // A version never changes, so the store can copy it.
                let found = blocking_scan(move || Ok(scan::scan_reader(reader)?)).await?;
                self.block(&dst, found)?;
                backend.copy_version(&meta, &dst, cond).await?
            } else {
                // Without versions the source may be rewritten at any time.
                let (scanned, found) = Scanned::take(self.scan_dir(), reader).await?;
                self.block(&dst, found)?;
                if backend
                    .head(&src)
                    .await?
                    .is_none_or(|m| m.etag != meta.etag)
                {
                    return Err(Error::Precondition(format!(
                        "{src} changed while it was copied"
                    )));
                }
                backend.put_file(&dst, &scanned.0, cond).await?
            }
        } else {
            backend.copy_version(&meta, &dst, cond).await?
        };
        if !self.quiet() {
            self.drive
                .log(&self.who(), "copy", &dst, &format!("from={src}"));
        }
        self.drive.notify(Change::Put(m.clone()));
        Ok(m)
    }

    /// Asks the user for more access.
    pub fn request_access(&self, prefix: &str, mode: Mode, reason: &str) -> Result<AccessRequest> {
        self.drive.request_access(&self.ctx, prefix, mode, reason)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Yes(Mutex<Vec<String>>);
    impl Presence for Yes {
        fn confirm(&self, reason: &str) -> std::result::Result<(), String> {
            self.0.lock().unwrap().push(reason.into());
            Ok(())
        }
    }

    fn drive(dir: &Path) -> (Drive, Arc<Yes>) {
        let yes = Arc::new(Yes(Mutex::default()));
        (Drive::open_local(dir).with_presence(yes.clone()), yes)
    }

    #[tokio::test]
    async fn an_agent_cannot_read_another_agents_home_without_a_grant() {
        let dir = tempfile::tempdir().unwrap();
        let (d, yes) = drive(dir.path());
        let user = d.session(Context::user());
        user.write(
            "agents/writer/outputs/report.md",
            b"draft".to_vec(),
            Condition::None,
        )
        .await
        .unwrap();
        user.write("public/rules.md", b"be kind".to_vec(), Condition::None)
            .await
            .unwrap();
        let rs = d.session(Context::agent("researcher", Some("local:lab")));
        assert_eq!(
            rs.read("agents/writer/outputs/report.md", None)
                .await
                .unwrap_err()
                .tag(),
            "forbidden"
        );
        assert_eq!(
            rs.ls("agents/writer/").await.unwrap_err().tag(),
            "forbidden"
        );
        assert_eq!(
            rs.read("public/rules.md", None).await.unwrap().0,
            b"be kind"
        );
        assert_eq!(
            rs.write("public/rules.md", b"x".to_vec(), Condition::None)
                .await
                .unwrap_err()
                .tag(),
            "forbidden"
        );
        rs.write(
            "agents/researcher/memory/MEMORY.md",
            b"notes".to_vec(),
            Condition::None,
        )
        .await
        .unwrap();
        rs.write("spaces/local-lab/out.txt", b"o".to_vec(), Condition::None)
            .await
            .unwrap();
        assert_eq!(
            rs.write("spaces/cloud-x/out.txt", b"o".to_vec(), Condition::None)
                .await
                .unwrap_err()
                .tag(),
            "forbidden"
        );
        // The agent asks; the user approves with presence; access is exact.
        let req = rs
            .request_access("agents/writer/outputs/", Mode::Read, "cite the draft")
            .unwrap();
        assert_eq!(d.requests().unwrap().len(), 1);
        let g = d.approve(&req.id, None).unwrap();
        assert!(d.requests().unwrap().is_empty());
        assert_eq!(yes.0.lock().unwrap().len(), 1, "presence was asked");
        assert_eq!(
            rs.read("agents/writer/outputs/report.md", None)
                .await
                .unwrap()
                .0,
            b"draft"
        );
        assert_eq!(
            rs.write(
                "agents/writer/outputs/report.md",
                b"x".to_vec(),
                Condition::None
            )
            .await
            .unwrap_err()
            .tag(),
            "forbidden"
        );
        d.revoke(&g.id).unwrap();
        assert_eq!(
            rs.read("agents/writer/outputs/report.md", None)
                .await
                .unwrap_err()
                .tag(),
            "forbidden"
        );
        let (events, ok) = d.audit().tail(50).unwrap();
        assert!(ok.is_ok());
        let actions: Vec<&str> = events.iter().rev().map(|e| e.action.as_str()).collect();
        for want in ["denied", "request", "grant", "approve", "read", "revoke"] {
            assert!(actions.contains(&want), "{want} in {actions:?}");
        }
    }

    /// The user declines the request (in another window, say) while the
    /// prompt of an approval is still up, or approves it there as well.
    struct Meanwhile {
        drive: Mutex<Option<Drive>>,
        approve: bool,
    }

    impl Presence for Meanwhile {
        fn confirm(&self, _: &str) -> std::result::Result<(), String> {
            // Once: the inner approval's own prompt is just confirmed.
            let drive = self.drive.lock().unwrap().take();
            if let Some(d) = drive {
                let id = d.requests().unwrap()[0].id.clone();
                if self.approve {
                    d.approve(&id, None).unwrap();
                } else {
                    d.deny(&id).unwrap();
                }
            }
            Ok(())
        }
    }

    #[test]
    fn a_request_settled_during_the_prompt_is_not_granted_again() {
        for approve in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let there = Arc::new(Meanwhile {
                drive: Mutex::default(),
                approve,
            });
            let d = Drive::open_local(dir.path()).with_presence(there.clone());
            *there.drive.lock().unwrap() = Some(d.clone());
            let ada = Context::agent("ada", None);
            let r = d
                .request_access(&ada, "agents/bob/", Mode::Read, "")
                .unwrap();
            assert_eq!(d.approve(&r.id, None).unwrap_err().tag(), "not_found");
            assert_eq!(d.grants().unwrap().len(), usize::from(approve));
            assert!(d.requests().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn grants_need_presence() {
        let dir = tempfile::tempdir().unwrap();
        let d = Drive::open_local(dir.path());
        assert_eq!(
            d.grant("agent:ada", "agents/bob/", Mode::Read, None, "")
                .unwrap_err()
                .tag(),
            "not_confirmed"
        );
        assert!(d.grants().unwrap().is_empty());
    }

    #[tokio::test]
    async fn secrets_are_kept_out_of_agent_homes() {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = drive(dir.path());
        let ada = d.session(Context::agent("ada", None));
        let leaked = format!("remember {}{}", "AKIA", "ABCDEFGHIJKLMNOP");
        let e = ada
            .write(
                "agents/ada/memory/MEMORY.md",
                leaked.clone().into_bytes(),
                Condition::None,
            )
            .await
            .unwrap_err();
        assert_eq!(e.tag(), "secret_detected");
        assert!(!e.to_string().contains("ABCDEFGHIJKLMNOP"), "{e}");
        let (events, _) = d.audit().tail(5).unwrap();
        assert_eq!(events[0].action, "secret_blocked");
        assert!(!events[0].detail.contains("ABCDEF"));
        // Outside agents/ the scanner does not run (the user's own files).
        d.session(Context::user())
            .write("spaces/x/env.txt", leaked.into_bytes(), Condition::None)
            .await
            .unwrap();
        assert_eq!(
            ada.write("agents/ada/.cua-lease", b"x".to_vec(), Condition::None)
                .await
                .unwrap_err()
                .tag(),
            "invalid_argument"
        );
    }

    /// A store whose content of `public/src` changes to a secret the moment
    /// the scan has read it. With `versions` off, it has no version ids.
    struct Swapping {
        store: FsBackend,
        versions: bool,
        swapped: std::sync::atomic::AtomicBool,
    }

    fn leak() -> Vec<u8> {
        format!("key {}{}", "AKIA", "ABCDEFGHIJKLMNOP").into_bytes()
    }

    impl Swapping {
        fn show(&self, m: ObjectMeta) -> ObjectMeta {
            let version = if self.versions {
                m.version
            } else {
                String::new()
            };
            ObjectMeta { version, ..m }
        }
    }

    #[async_trait::async_trait]
    impl Backend for Swapping {
        fn kind(&self) -> &'static str {
            "swapping"
        }
        async fn put(&self, k: &str, b: Vec<u8>, c: Condition) -> Result<ObjectMeta> {
            Ok(self.show(self.store.put(k, b, c).await?))
        }
        async fn get(&self, k: &str, v: Option<&str>) -> Result<(Vec<u8>, ObjectMeta)> {
            let (b, m) = self.store.get(k, v).await?;
            Ok((b, self.show(m)))
        }
        async fn head(&self, k: &str) -> Result<Option<ObjectMeta>> {
            Ok(self.store.head(k).await?.map(|m| self.show(m)))
        }
        async fn list(&self, p: &str) -> Result<Vec<ObjectMeta>> {
            self.store.list(p).await
        }
        async fn delete(&self, k: &str, c: Condition) -> Result<()> {
            self.store.delete(k, c).await
        }
        async fn versions(&self, k: &str) -> Result<Vec<VersionInfo>> {
            self.store.versions(k).await
        }
        async fn get_range(&self, k: &str, v: &str, o: u64, l: u64) -> Result<Vec<u8>> {
            let v = Some(v).filter(|v| !v.is_empty());
            let (b, _) = self.store.get(k, v).await?;
            let start = (o as usize).min(b.len());
            let end = (start + l as usize).min(b.len());
            if !self.swapped.swap(true, std::sync::atomic::Ordering::SeqCst) {
                self.store.put(k, leak(), Condition::None).await?;
            }
            Ok(b[start..end].to_vec())
        }
    }

    #[tokio::test]
    async fn a_copy_into_an_agent_home_is_what_was_scanned() {
        for versions in [true, false] {
            for only_new in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let store = FsBackend::new(dir.path().join("data"));
                store
                    .put("public/src", b"clean".to_vec(), Condition::None)
                    .await
                    .unwrap();
                let backend = Swapping {
                    store: store.clone(),
                    versions,
                    swapped: Default::default(),
                };
                let d = Drive::new(Arc::new(backend), dir.path().join("state"));
                let s = d.session(Context::user());
                let (from, to) = ("public/src", "agents/ada/dst");
                let copied = if only_new {
                    s.copy_new(from, to).await
                } else {
                    s.copy(from, to).await
                };
                assert_eq!(store.get(from, None).await.unwrap().0, leak());
                if versions {
                    copied.unwrap();
                    assert_eq!(store.get(to, None).await.unwrap().0, b"clean");
                } else {
                    assert_eq!(copied.unwrap_err().tag(), "precondition_failed");
                    assert!(store.head(to).await.unwrap().is_none());
                    let left = fs::read_dir(dir.path().join("state/scanning")).unwrap();
                    assert_eq!(left.count(), 0, "nothing is left behind");
                }
                // What is there now is scanned as well.
                let e = s.copy(from, to).await.unwrap_err();
                assert_eq!(e.tag(), "secret_detected");
            }
        }
    }

    /// A file that changes once the store starts to take it (an agent's
    /// spool): the store gets the bytes the scanner saw.
    #[tokio::test]
    async fn a_file_written_into_an_agent_home_is_what_was_scanned() {
        struct Late {
            store: FsBackend,
            local: PathBuf,
        }
        #[async_trait::async_trait]
        impl Backend for Late {
            fn kind(&self) -> &'static str {
                "late"
            }
            async fn put(&self, k: &str, b: Vec<u8>, c: Condition) -> Result<ObjectMeta> {
                self.store.put(k, b, c).await
            }
            async fn put_file(&self, k: &str, f: &Path, c: Condition) -> Result<ObjectMeta> {
                fs::write(&self.local, leak())?;
                self.store.put_file(k, f, c).await
            }
            async fn get(&self, k: &str, v: Option<&str>) -> Result<(Vec<u8>, ObjectMeta)> {
                self.store.get(k, v).await
            }
            async fn head(&self, k: &str) -> Result<Option<ObjectMeta>> {
                self.store.head(k).await
            }
            async fn list(&self, p: &str) -> Result<Vec<ObjectMeta>> {
                self.store.list(p).await
            }
            async fn delete(&self, k: &str, c: Condition) -> Result<()> {
                self.store.delete(k, c).await
            }
            async fn versions(&self, k: &str) -> Result<Vec<VersionInfo>> {
                self.store.versions(k).await
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let store = FsBackend::new(dir.path().join("data"));
        let local = dir.path().join("spool");
        fs::write(&local, b"clean").unwrap();
        let late = Late {
            store: store.clone(),
            local: local.clone(),
        };
        let d = Drive::new(Arc::new(late), dir.path().join("state"));
        let s = d.session(Context::user());
        s.write_file("agents/ada/a", &local, Condition::None)
            .await
            .unwrap();
        assert_eq!(store.get("agents/ada/a", None).await.unwrap().0, b"clean");
        let e = s
            .write_file("agents/ada/a", &local, Condition::None)
            .await
            .unwrap_err();
        assert_eq!(e.tag(), "secret_detected");
        let left = fs::read_dir(dir.path().join("state/scanning")).unwrap();
        assert_eq!(left.count(), 0);
    }

    /// A store of large files: one is read in ranges and written from a
    /// file, never held whole.
    struct Large(FsBackend);

    #[async_trait::async_trait]
    impl Backend for Large {
        fn kind(&self) -> &'static str {
            "large"
        }
        async fn put(&self, k: &str, b: Vec<u8>, _: Condition) -> Result<ObjectMeta> {
            panic!("{k}: {} bytes written from memory", b.len())
        }
        async fn get(&self, k: &str, _: Option<&str>) -> Result<(Vec<u8>, ObjectMeta)> {
            panic!("{k} read into memory")
        }
        async fn get_range(&self, k: &str, v: &str, o: u64, l: u64) -> Result<Vec<u8>> {
            self.0.get_range(k, v, o, l).await
        }
        async fn put_file(&self, k: &str, f: &Path, c: Condition) -> Result<ObjectMeta> {
            self.0.put_file(k, f, c).await
        }
        async fn head(&self, k: &str) -> Result<Option<ObjectMeta>> {
            self.0.head(k).await
        }
        async fn list(&self, p: &str) -> Result<Vec<ObjectMeta>> {
            self.0.list(p).await
        }
        async fn delete(&self, k: &str, c: Condition) -> Result<()> {
            self.0.delete(k, c).await
        }
        async fn versions(&self, k: &str) -> Result<Vec<VersionInfo>> {
            self.0.versions(k).await
        }
    }

    /// Whoever may write a file may restore it, and a file may be larger than
    /// this machine's memory.
    #[tokio::test]
    async fn a_restore_never_holds_the_file_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsBackend::new(dir.path().join("data"));
        let d = Drive::new(Arc::new(Large(store.clone())), dir.path().join("state"));
        let old = vec![b'a'; (9 << 20) + 7];
        for (key, who) in [
            ("public/a", Context::user()),
            ("agents/ada/a", Context::agent("ada", None)),
        ] {
            let s = d.session(who);
            let put = |b: Vec<u8>| store.put(key, b, Condition::None);
            // The rest of a file with a secret in it comes back too.
            let long = [leak(), b"\n".to_vec(), old.clone()].concat();
            let secret = put(long.clone()).await.unwrap();
            let first = put(old.clone()).await.unwrap();
            let second = put(b"new".to_vec()).await.unwrap();
            let m = s.restore(key, &first.version).await.unwrap();
            assert_eq!((m.size, &m.etag), (first.size, &first.etag), "{key}");
            assert!(m.version > second.version, "{key}: a new version");
            assert!(store.get(key, None).await.unwrap().0 == old, "{key}");
            // An agent home still takes no secret back.
            let r = s.restore(key, &secret.version).await;
            if key.starts_with("agents/") {
                assert_eq!(r.unwrap_err().tag(), "secret_detected");
                assert_eq!(store.head(key).await.unwrap(), Some(m));
            } else {
                r.unwrap();
                assert!(store.get(key, None).await.unwrap().0 == long, "{key}");
            }
            // A delete is no content to go back to.
            store.delete(key, Condition::None).await.unwrap();
            let gone = store.versions(key).await.unwrap().remove(0);
            assert!(gone.deleted);
            let e = s.restore(key, &gone.version).await.unwrap_err();
            assert_eq!(e.tag(), "not_found", "{key}");
        }
        let left = fs::read_dir(dir.path().join("state/scanning")).unwrap();
        assert_eq!(left.count(), 0, "nothing is left behind");
    }

    #[tokio::test]
    async fn a_new_name_every_machine_can_hold() {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = drive(dir.path());
        let s = d.session(Context::user());
        let local = dir.path().join("f");
        fs::write(&local, b"x").unwrap();
        s.write("public/a", b"x".to_vec(), Condition::None)
            .await
            .unwrap();
        for k in ["public/C:x", "public/nul.txt", "public/a\\b"] {
            let refused = [
                s.write(k, vec![], Condition::None).await.err(),
                s.write_file(k, &local, Condition::None).await.err(),
                s.copy("public/a", k).await.err(),
                s.copy_new("public/a", k).await.err(),
                s.mkdir(k).await.err(),
            ];
            for e in refused {
                assert_eq!(e.expect(k).tag(), "invalid_argument", "{k}");
            }
        }
        // In a batch only that file is kept out.
        let (written, blocked) = s
            .write_many_quiet(vec![
                ("public/b".into(), vec![]),
                ("public/12:30".into(), vec![]),
            ])
            .await
            .unwrap_or_default();
        if !cfg!(windows) {
            assert_eq!((written.len(), blocked.len()), (1, 1), "{blocked:?}");
        }
        assert_eq!(
            s.restore("public/a", "C:\\Users\\me\\.ssh\\id_ed25519")
                .await
                .unwrap_err()
                .tag(),
            "invalid_argument"
        );
    }

    #[tokio::test]
    async fn a_removed_agents_home_can_be_deleted_down_to_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = drive(dir.path());
        let b = d.backend();
        let user = d.session(Context::user());
        user.write("agents/gone/notes.md", b"n".to_vec(), Condition::None)
            .await
            .unwrap();
        for k in [
            "agents/gone/.cua-manifest.json",
            "agents/gone/.cua-lease",
            "agents/gone/sub/.cua-keep",
            "agents/kept/.cua-manifest.json",
        ] {
            b.put(k, b"{}".to_vec(), Condition::None).await.unwrap();
        }
        // The user cannot touch the reserved names themselves.
        assert_eq!(
            user.delete("agents/gone/.cua-manifest.json", Condition::None)
                .await
                .unwrap_err()
                .tag(),
            "invalid_argument"
        );
        let mut gone = d.forget_agent_home("gone").await.unwrap();
        gone.sort();
        assert_eq!(
            gone,
            [
                "agents/gone/.cua-lease",
                "agents/gone/.cua-manifest.json",
                "agents/gone/sub/.cua-keep"
            ]
        );
        // Its own files stay until the user deletes them; then nothing is left.
        user.delete("agents/gone/notes.md", Condition::None)
            .await
            .unwrap();
        assert!(b.list("agents/gone/").await.unwrap().is_empty());
        // Another agent's home is untouched.
        assert_eq!(b.list("agents/kept/").await.unwrap().len(), 1);
        assert!(d.forget_agent_home("../x").await.is_err());
    }

    #[tokio::test]
    async fn listings_show_only_what_the_session_can_reach() {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = drive(dir.path());
        let user = d.session(Context::user());
        for k in [
            "agents/ada/a.md",
            "agents/bob/b.md",
            "public/p.md",
            "spaces/local-w/s.md",
        ] {
            user.write(k, b"x".to_vec(), Condition::None).await.unwrap();
        }
        let ada = d.session(Context::agent("ada", Some("local:w")));
        let names = |v: Vec<Entry>| v.into_iter().map(|e| e.path).collect::<Vec<_>>();
        assert_eq!(
            names(ada.ls("").await.unwrap()),
            ["agents/", "public/", "spaces/"]
        );
        assert_eq!(names(ada.ls("agents/").await.unwrap()), ["agents/ada/"]);
        assert_eq!(names(ada.ls("spaces").await.unwrap()), ["spaces/local-w/"]);
        let u = names(user.ls("agents/").await.unwrap());
        assert_eq!(u, ["agents/ada/", "agents/bob/"]);
        // A brand new agent sees its (empty) home.
        let cy = d.session(Context::agent("cy", None));
        assert_eq!(names(cy.ls("agents/").await.unwrap()), ["agents/cy/"]);
        // History and restore.
        let m1 = user
            .write("public/p.md", b"v2".to_vec(), Condition::None)
            .await
            .unwrap();
        let hist = user.history("public/p.md").await.unwrap();
        assert_eq!(hist.len(), 2);
        assert!(hist[0].latest && hist[0].version == m1.version);
        user.restore("public/p.md", &hist[1].version).await.unwrap();
        assert_eq!(user.read("public/p.md", None).await.unwrap().0, b"x");
    }

    fn mount(prefix: &str, mode: Mode) -> crate::acl::MountAccess {
        crate::acl::MountAccess {
            prefix: prefix.into(),
            mode,
        }
    }

    #[tokio::test]
    async fn a_space_sees_only_the_named_volumes_it_mounted() {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = drive(dir.path());
        let user = d.session(Context::user());
        for k in [
            "volumes/shared/a.txt",
            "volumes/shared/sub/b.txt",
            "volumes/secret/s.txt",
            "volumes/other/o.txt",
        ] {
            user.write(k, b"x".to_vec(), Condition::None).await.unwrap();
        }
        let ctx = Context::space("local:w").with_mounts(vec![
            mount("volumes/shared/", Mode::ReadWrite),
            mount("volumes/other/", Mode::Read),
        ]);
        let s = d.session(ctx);
        let names = |v: Vec<Entry>| v.into_iter().map(|e| e.path).collect::<Vec<_>>();
        assert_eq!(
            names(s.ls("").await.unwrap()),
            ["public/", "spaces/", "volumes/"]
        );
        assert_eq!(
            names(s.ls("volumes/").await.unwrap()),
            ["volumes/other/", "volumes/shared/"]
        );
        assert_eq!(s.read("volumes/shared/a.txt", None).await.unwrap().0, b"x");
        s.write("volumes/shared/new.txt", b"n".to_vec(), Condition::None)
            .await
            .unwrap();
        assert_eq!(
            user.read("volumes/shared/new.txt", None).await.unwrap().0,
            b"n"
        );
        // Read-only means read-only.
        assert_eq!(s.read("volumes/other/o.txt", None).await.unwrap().0, b"x");
        assert_eq!(
            s.write("volumes/other/o.txt", b"y".to_vec(), Condition::None)
                .await
                .unwrap_err()
                .tag(),
            "forbidden"
        );
        assert_eq!(
            s.delete("volumes/other/o.txt", Condition::None)
                .await
                .unwrap_err()
                .tag(),
            "forbidden"
        );
        // A volume it did not mount is invisible and refused.
        assert_eq!(
            s.read("volumes/secret/s.txt", None)
                .await
                .unwrap_err()
                .tag(),
            "forbidden"
        );
        assert_eq!(
            s.ls("volumes/secret/").await.unwrap_err().tag(),
            "forbidden"
        );
        assert_eq!(
            s.write("volumes/secret/x", b"y".to_vec(), Condition::None)
                .await
                .unwrap_err()
                .tag(),
            "forbidden"
        );
        // A Space without mounts sees none of them, and a mount made by
        // one Space does not leak to another.
        let bare = d.session(Context::space("local:v"));
        assert_eq!(names(bare.ls("").await.unwrap()), ["public/", "spaces/"]);
        assert_eq!(
            bare.read("volumes/shared/a.txt", None)
                .await
                .unwrap_err()
                .tag(),
            "forbidden"
        );
        // An agent acting in the Space keeps the mounts of that Space.
        let ada = d.session(
            Context::agent("ada", Some("local:w"))
                .with_mounts(vec![mount("volumes/shared/", Mode::Read)]),
        );
        assert!(ada.read("volumes/shared/a.txt", None).await.is_ok());
        assert!(
            ada.write("volumes/shared/z", b"y".to_vec(), Condition::None)
                .await
                .is_err()
        );
        // The user's context never takes mounts.
        assert!(
            Context::user()
                .with_mounts(vec![mount("volumes/x/", Mode::Read)])
                .mounts
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_mounted_subfolder_grants_only_that_folder() {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = drive(dir.path());
        let user = d.session(Context::user());
        for k in [
            "volumes/v/in/a.txt",
            "volumes/v/out/b.txt",
            "volumes/v/top.txt",
        ] {
            user.write(k, b"x".to_vec(), Condition::None).await.unwrap();
        }
        let s = d.session(
            Context::space("local:w").with_mounts(vec![mount("volumes/v/in/", Mode::ReadWrite)]),
        );
        assert!(s.read("volumes/v/in/a.txt", None).await.is_ok());
        assert!(s.read("volumes/v/out/b.txt", None).await.is_err());
        assert!(s.read("volumes/v/top.txt", None).await.is_err());
        let names = |v: Vec<Entry>| v.into_iter().map(|e| e.path).collect::<Vec<_>>();
        assert_eq!(names(s.ls("volumes/v/").await.unwrap()), ["volumes/v/in/"]);
    }

    #[tokio::test]
    async fn removing_a_volume_tree_keeps_history_and_other_volumes() {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = drive(dir.path());
        let user = d.session(Context::user());
        user.mkdir("volumes/gone/empty").await.unwrap();
        for k in [
            "volumes/gone/a.txt",
            "volumes/gone/d/b.txt",
            "volumes/kept/c.txt",
        ] {
            user.write(k, b"x".to_vec(), Condition::None).await.unwrap();
        }
        assert_eq!(user.remove_tree("volumes/gone/").await.unwrap(), 2);
        assert!(d.backend().list("volumes/gone/").await.unwrap().is_empty());
        assert_eq!(d.backend().list("volumes/kept/").await.unwrap().len(), 1);
        // The deleted file is restorable.
        assert!(!user.history("volumes/gone/a.txt").await.unwrap().is_empty());
        // The root and the areas are not a volume.
        for area in ["", "spaces/", "agents/", "volumes/", "public", "Public/"] {
            assert!(user.remove_tree(area).await.is_err(), "{area:?}");
        }
        // A Space cannot remove a tree it only reads.
        let s = d.session(
            Context::space("local:w").with_mounts(vec![mount("volumes/kept/", Mode::Read)]),
        );
        assert_eq!(
            s.remove_tree("volumes/kept/").await.unwrap_err().tag(),
            "forbidden"
        );
    }

    #[tokio::test]
    async fn a_space_cannot_alter_its_history_in_any_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = drive(dir.path());
        let user = d.session(Context::user());
        let real = [
            "spaces/local-w/sessions/s1/fence",
            "spaces/local-w/thread/members.json",
        ];
        for k in real {
            user.write(k, b"true".to_vec(), Condition::None)
                .await
                .unwrap();
        }
        let s = d.session(Context::space("local:w"));
        s.write("spaces/local-w/out.txt", b"o".to_vec(), Condition::None)
            .await
            .unwrap();
        for k in [
            "spaces/local-w/sessions/s1/fence",
            "spaces/local-w/Sessions/s1/fence",
            "spaces/local-w/SESSIONS/s1/fence",
            "spaces/local-w/Thread/members.json",
            "spaces/local-w/THREAD/members.json",
        ] {
            let forbidden = [
                s.write(k, b"forged".to_vec(), Condition::None).await.err(),
                s.write_many_quiet(vec![(k.into(), b"forged".to_vec())])
                    .await
                    .err(),
                s.copy("spaces/local-w/out.txt", k).await.err(),
                s.delete(k, Condition::None).await.err(),
                s.mkdir(k).await.err(),
            ];
            for e in forbidden {
                assert_eq!(e.expect(k).tag(), "forbidden", "{k}");
            }
        }
        // Not through the folder that holds them either, and nothing in it
        // goes when one file may not.
        assert_eq!(
            s.remove_tree("spaces/local-w/").await.unwrap_err().tag(),
            "forbidden"
        );
        s.read("spaces/local-w/out.txt", None).await.unwrap();
        for k in real {
            assert_eq!(user.read(k, None).await.unwrap().0, b"true", "{k}");
        }
        // The drive's own names are reserved in any case too.
        let ada = d.session(Context::agent("ada", Some("local:w")));
        assert_eq!(
            ada.write("agents/ada/.CUA-Lease", b"x".to_vec(), Condition::None)
                .await
                .unwrap_err()
                .tag(),
            "invalid_argument"
        );
        s.write("spaces/local-w/tmp/a", b"a".to_vec(), Condition::None)
            .await
            .unwrap();
        assert_eq!(s.remove_tree("spaces/local-w/tmp/").await.unwrap(), 1);
    }

    #[tokio::test]
    async fn reserved_names_cannot_be_restored_or_removed_as_folders() {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = drive(dir.path());
        let b = d.backend();
        let ada = d.session(Context::agent("ada", None));
        for name in [".cua-lease", ".CUA-lease"] {
            let file = format!("agents/ada/{name}");
            let marker = format!("agents/ada/{name}-dir/{FOLDER_MARKER}");
            let old = b
                .put(&file, b"old".to_vec(), Condition::None)
                .await
                .unwrap();
            b.put(&file, b"held".to_vec(), Condition::None)
                .await
                .unwrap();
            b.put(&marker, vec![], Condition::None).await.unwrap();
            let e = ada.restore(&file, &old.version).await.unwrap_err();
            assert_eq!(e.tag(), "invalid_argument", "{file}");
            assert_eq!(b.get(&file, None).await.unwrap().0, b"held");
            let e = ada
                .rmdir(&format!("agents/ada/{name}-dir"))
                .await
                .unwrap_err();
            assert_eq!(e.tag(), "invalid_argument", "{marker}");
            assert!(b.head(&marker).await.unwrap().is_some());
        }
    }

    #[tokio::test]
    async fn removing_anothers_folder_does_not_say_whether_it_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = drive(dir.path());
        d.session(Context::agent("ada", None))
            .write("agents/ada/full/a.md", b"a".to_vec(), Condition::None)
            .await
            .unwrap();
        let bob = d.session(Context::agent("bob", None));
        for folder in ["agents/ada/full", "agents/ada/none"] {
            let e = bob.rmdir(folder).await.unwrap_err();
            assert_eq!(e.tag(), "forbidden", "{folder}");
        }
    }

    #[tokio::test]
    async fn one_space_cannot_read_or_write_anothers_folder() {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = drive(dir.path());
        let a = "local:a--00000001";
        let b = "local:b--00000002";
        let sa = d.session(Context::space(a));
        let sb = d.session(Context::space(b));
        let ada = d.session(Context::agent("ada", Some(b)));
        sa.write(
            "spaces/local-a--00000001/out.txt",
            b"A".to_vec(),
            Condition::None,
        )
        .await
        .unwrap();
        for who in [&sb, &ada] {
            let e = who
                .read("spaces/local-a--00000001/out.txt", None)
                .await
                .unwrap_err();
            assert_eq!(e.tag(), "forbidden");
            let e = who
                .write("spaces/local-a--00000001/x", b"x".to_vec(), Condition::None)
                .await
                .unwrap_err();
            assert_eq!(e.tag(), "forbidden");
            assert!(who.ls("spaces/local-a--00000001").await.is_err());
        }
    }

    #[tokio::test]
    async fn a_space_made_again_under_the_same_name_starts_empty() {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = drive(dir.path());
        let first = "local:work--0a0a0a0a";
        let again = "local:work--0b0b0b0b";
        let s1 = d.session(Context::space(first));
        s1.write(
            "spaces/local-work--0a0a0a0a/secret.txt",
            b"old".to_vec(),
            Condition::None,
        )
        .await
        .unwrap();
        let s2 = d.session(Context::space(again));
        // Its own folder is empty, and the earlier Space's is out of reach.
        assert!(
            s2.ls("spaces/local-work--0b0b0b0b")
                .await
                .unwrap_or_default()
                .is_empty()
        );
        assert_eq!(
            s2.read("spaces/local-work--0a0a0a0a/secret.txt", None)
                .await
                .unwrap_err()
                .tag(),
            "forbidden"
        );
        assert_eq!(
            s2.read("spaces/local-work--0b0b0b0b/secret.txt", None)
                .await
                .unwrap_err()
                .tag(),
            "not_found"
        );
    }

    #[tokio::test]
    async fn public_is_refused_without_a_grant_and_opens_read_only_with_one() {
        let dir = tempfile::tempdir().unwrap();
        let (d, yes) = drive(dir.path());
        d.session(Context::user())
            .write("public/rules.md", b"be kind".to_vec(), Condition::None)
            .await
            .unwrap();
        let id = "local:w--0a0a0a0a";
        let space = d.session(Context::space(id).isolated());
        let agent = d.session(Context::agent("ada", Some(id)).isolated());
        for s in [&space, &agent] {
            assert_eq!(
                s.read("public/rules.md", None).await.unwrap_err().tag(),
                "forbidden"
            );
            assert!(!s.ls("").await.unwrap().iter().any(|e| e.name == "public"));
        }
        // A request is the way to ask.
        space
            .request_access("public/", Mode::Read, "rules")
            .unwrap();
        // The user's grant (with presence) is for the Space; its agent has it too.
        let g = d
            .grant(
                &format!("space:{}", path::space_folder_name(id)),
                "public/",
                Mode::Read,
                None,
                "",
            )
            .unwrap();
        assert_eq!(yes.0.lock().unwrap().len(), 1);
        for s in [&space, &agent] {
            assert_eq!(s.read("public/rules.md", None).await.unwrap().0, b"be kind");
            assert_eq!(
                s.write("public/rules.md", b"x".to_vec(), Condition::None)
                    .await
                    .unwrap_err()
                    .tag(),
                "forbidden"
            );
        }
        // Revoking closes it at once.
        d.revoke(&g.id).unwrap();
        assert!(space.read("public/rules.md", None).await.is_err());
        // A Space of the same tree gets it through one `tree:` grant.
        let root = "local:lead--0c0c0c0c";
        let kid = d.session(
            Context::space("local:kid--0d0d0d0d")
                .with_tree(root)
                .isolated(),
        );
        let stranger = d.session(
            Context::space("local:x--0e0e0e0e")
                .with_tree("local:x--0e0e0e0e")
                .isolated(),
        );
        d.grant(
            &format!("tree:{}", path::space_folder_name(root)),
            "public/",
            Mode::Read,
            None,
            "",
        )
        .unwrap();
        assert!(kid.read("public/rules.md", None).await.is_ok());
        assert!(stranger.read("public/rules.md", None).await.is_err());
    }

    /// Writes to a file the moment it has been copied, once.
    struct Busy {
        store: FsBackend,
        written: std::sync::atomic::AtomicBool,
        /// Where the write lands: the file moved, or its new name.
        at: &'static str,
    }

    impl Busy {
        async fn write(&self) -> Result<()> {
            if !self.written.swap(true, std::sync::atomic::Ordering::SeqCst) {
                let late = b"late".to_vec();
                self.store.put(self.at, late, Condition::None).await?;
            }
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl Backend for Busy {
        fn kind(&self) -> &'static str {
            "busy"
        }
        async fn put(&self, k: &str, b: Vec<u8>, c: Condition) -> Result<ObjectMeta> {
            self.store.put(k, b, c).await
        }
        async fn get(&self, k: &str, v: Option<&str>) -> Result<(Vec<u8>, ObjectMeta)> {
            self.store.get(k, v).await
        }
        async fn head(&self, k: &str) -> Result<Option<ObjectMeta>> {
            let found = self.store.head(k).await?;
            if k == self.at && found.is_none() {
                self.write().await?;
            }
            Ok(found)
        }
        async fn list(&self, p: &str) -> Result<Vec<ObjectMeta>> {
            self.store.list(p).await
        }
        async fn delete(&self, k: &str, c: Condition) -> Result<()> {
            self.store.delete(k, c).await
        }
        async fn versions(&self, k: &str) -> Result<Vec<VersionInfo>> {
            self.store.versions(k).await
        }
        async fn copy_version(
            &self,
            src: &ObjectMeta,
            to: &str,
            c: Condition,
        ) -> Result<ObjectMeta> {
            // A name taken at the last moment.
            if self.at == to {
                self.write().await?;
            }
            let m = self.store.copy_version(src, to, c).await?;
            self.write().await?;
            Ok(m)
        }
    }

    /// A file written while its Space's folder moves is neither lost with
    /// the old name nor lost under the new one.
    #[tokio::test]
    async fn moving_a_space_folder_keeps_what_is_written_meanwhile() {
        const OLD: &str = "spaces/local-work/a.txt";
        const NEW: &str = "spaces/local-work--0a0a0a0a/a.txt";
        for (at, old, new) in [(OLD, None, "late"), (NEW, Some("first"), "late")] {
            let dir = tempfile::tempdir().unwrap();
            let store = FsBackend::new(dir.path().join("data"));
            let first = b"first".to_vec();
            store.put(OLD, first, Condition::None).await.unwrap();
            let busy = Busy {
                store: store.clone(),
                written: Default::default(),
                at,
            };
            let d = Drive::new(Arc::new(busy), dir.path().join("state"));
            d.migrate_space_folder("local:work", "local:work--0a0a0a0a")
                .await
                .unwrap();
            let read = async |key| match store.get(key, None).await {
                Ok((b, _)) => Some(String::from_utf8(b).unwrap()),
                Err(_) => None,
            };
            assert_eq!(read(OLD).await.as_deref(), old, "{at}");
            assert_eq!(read(NEW).await.as_deref(), Some(new), "{at}");
        }
    }

    #[tokio::test]
    async fn an_old_space_folder_moves_to_its_id_and_keeps_its_grants_and_public() {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = drive(dir.path());
        let user = d.session(Context::user());
        user.write(
            "spaces/local-work/out.txt",
            b"kept".to_vec(),
            Condition::None,
        )
        .await
        .unwrap();
        user.write(
            "spaces/local-work/sub/deep.txt",
            b"deep".to_vec(),
            Condition::None,
        )
        .await
        .unwrap();
        user.write(
            "spaces/local-work-2/other.txt",
            b"no".to_vec(),
            Condition::None,
        )
        .await
        .unwrap();
        user.write("public/rules.md", b"r".to_vec(), Condition::None)
            .await
            .unwrap();
        d.grant("space:local-work", "volumes/data/", Mode::Read, None, "")
            .unwrap();
        d.grant("agent:bob", "spaces/local-work/sub/", Mode::Read, None, "")
            .unwrap();
        let vid = "local:work--0a0a0a0a";
        let moved = d.migrate_space_folder("local:work", vid).await.unwrap();
        assert_eq!(moved, 2);
        let b = d.backend();
        assert!(b.list("spaces/local-work/").await.unwrap().is_empty());
        assert_eq!(
            b.list("spaces/local-work--0a0a0a0a/").await.unwrap().len(),
            2
        );
        // A Space whose name only starts the same is not touched.
        assert_eq!(b.list("spaces/local-work-2/").await.unwrap().len(), 1);
        let space = d.session(Context::space(vid).isolated());
        assert_eq!(
            space
                .read("spaces/local-work--0a0a0a0a/out.txt", None)
                .await
                .unwrap()
                .0,
            b"kept"
        );
        let grants = d.grants().unwrap();
        assert!(
            grants
                .iter()
                .any(|g| g.principal == "space:local-work--0a0a0a0a")
        );
        assert!(
            grants
                .iter()
                .any(|g| g.principal == "agent:bob"
                    && g.prefix == "spaces/local-work--0a0a0a0a/sub/")
        );
        // The daemon's one-time read-only grant keeps public/ readable.
        assert!(space.read("public/rules.md", None).await.is_err());
        d.grant_migrated(
            &format!("space:{}", path::space_folder_name(vid)),
            "public/",
            Mode::Read,
            "kept",
        )
        .unwrap();
        d.grant_migrated(
            &format!("space:{}", path::space_folder_name(vid)),
            "public/",
            Mode::Read,
            "kept",
        )
        .unwrap();
        assert_eq!(
            d.grants()
                .unwrap()
                .iter()
                .filter(|g| g.prefix == "public/")
                .count(),
            1,
            "asked twice, granted once"
        );
        assert!(space.read("public/rules.md", None).await.is_ok());
        assert!(
            space
                .write("public/rules.md", b"w".to_vec(), Condition::None)
                .await
                .is_err()
        );
        // Moving again is a no-op.
        assert_eq!(d.migrate_space_folder("local:work", vid).await.unwrap(), 0);
    }

    /// The disk finds a folder by either way to write its accents, of
    /// different lengths, and lists its files under the one they were stored
    /// with.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_folder_lists_the_same_however_its_accents_are_written() {
        let dir = tempfile::tempdir().unwrap();
        let (d, _) = drive(dir.path());
        let user = d.session(Context::user());
        let (stored, asked) = ("public/\u{e9}/", "public/e\u{301}/");
        for name in ["\u{65e5}\u{672c}", "sub/x.md"] {
            let key = format!("{stored}{name}");
            user.write(&key, b"x".to_vec(), Condition::None)
                .await
                .unwrap();
        }
        let names = async |folder| {
            let all = user.ls(folder).await.unwrap();
            all.into_iter().map(|e| e.name).collect::<Vec<_>>()
        };
        assert_eq!(names(stored).await, ["sub", "\u{65e5}\u{672c}"]);
        assert_eq!(names(asked).await, ["sub", "\u{65e5}\u{672c}"]);
        let none = std::collections::BTreeMap::new();
        let p = crate::sync::pull(&user, asked, &none).await.unwrap();
        let held: Vec<_> = p.held.into_iter().collect();
        assert_eq!(held, ["sub/x.md", "\u{65e5}\u{672c}"]);
    }
}
