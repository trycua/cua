// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The drive as a localhost NFSv3 server (feature `nfs`), which macOS
//! mounts with its built-in client: no kernel extension, no system
//! extension, no approval step. This is the macOS mount until the FSKit
//! module ships signed (see the Cua Volume guide).
//!
//! NFSv3 believes whatever user a client claims, and a loopback port is
//! open to every user and program on the machine, so neither says who is
//! asking. This machine's own mount ([`NfsServer::start_host`]) connects to
//! a UNIX socket in a private folder, which takes only the kernel's NFS
//! client and passes calls only for the user running this process (and
//! root). A Space's guest ([`NfsServer::start_for_guest`]) gets streams of
//! its own ([`NfsServer::connect`]) and nothing to connect to.
//!
//! The host's server listens on the same socket and takes the
//! [`HandleKey`] it had before (kept in the cua home), so a daemon that
//! restarted after a crash serves the mount the last one left, and the
//! kernel's client reconnects to it instead of reporting the server gone
//! ("Server connections interrupted"). Each serves one
//! [`Vfs`]. NFSv3 has no open or close, so a written file uploads after
//! [`crate::vfs::UPLOAD_IDLE`] without writes; unmounting (or stopping
//! the server) uploads whatever is left first.

#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nfsserve::nfs::{
    cookieverf3, fattr3, fileid3, filename3, fsinfo3, ftype3, nfs_fh3, nfspath3, nfsstat3,
    nfstime3, sattr3, set_size3, specdata3,
};
use nfsserve::tcp::{NFSTcp, NFSTcpListener};
use nfsserve::vfs::{DirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinSet;

use crate::nfs_gate::Gate;
use crate::vfs::{Attr, OP_DEADLINE, Vfs, errno, libc_errno};
use crate::{Error, Result};

/// The first component of a per-mount export name: `/cua-volume-<id>`
/// mounts the root like `/` does. A guest names each mount this way (with
/// its own id) so a client that caches by server and export (Windows keeps
/// the root handle and directory listings of `\\\\127.0.0.1\\<export>`
/// across mounts) never reuses an earlier view's.
pub const EXPORT_PREFIX: &str = "cua-volume-";

/// Largest read or write the client is told to use.
const IO_SIZE: u32 = 1024 * 1024;

/// What makes a server's file handles its own: every handle it hands out
/// carries both halves. This machine's mount keeps it across restarts (see
/// [`NfsServer::start_host`]).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandleKey {
    /// Unique per server in this process (nfsserve's default is one per
    /// process), so a client never mistakes one view's handles or cached
    /// listings for another's: two Spaces, or a Space's view after an
    /// agent's, get different handles for the same file. Also the server's
    /// file system id.
    generation: u64,
    /// Random, so a handle is never guessed: NFS asks nothing else of
    /// whoever presents one.
    secret: String,
}

impl std::fmt::Debug for HandleKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HandleKey")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl HandleKey {
    #[allow(clippy::new_without_default)]
    pub fn new() -> HandleKey {
        HandleKey {
            generation: next_generation(),
            secret: random_key(),
        }
    }
}

/// 128 random bits, in hex.
fn random_key() -> String {
    hex::encode(rand::random::<[u8; 16]>())
}

/// Compares in a time that does not depend on where the two differ.
fn same_key(a: &[u8], b: &[u8]) -> bool {
    use subtle::ConstantTimeEq as _;
    a.ct_eq(b).into()
}

/// The entry `n` of the folder `dirid`, if there is one. A store that cannot
/// say is an error, not an absent file: [`Vfs::create`] empties a file that
/// is there.
async fn existing(v: &Vfs, dirid: fileid3, n: &str) -> Result<Option<Attr>> {
    match v.lookup(dirid, n).await {
        Ok(a) => Ok(Some(a)),
        Err(Error::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

struct NfsFs {
    vfs: Arc<Vfs>,
    uid: u32,
    gid: u32,
    /// Writable entries are writable by anyone (a guest's client, whose
    /// uid is not the host's; the access rules are enforced here).
    shared: bool,
    key: HandleKey,
    /// What a MOUNT path starts with; only [`Gate::relay`] adds it.
    mount_key: Arc<str>,
    /// This process's server instance: the readdir cookie and write
    /// verifier. Unlike the generation it always changes with a restart, so
    /// a client that reconnects to a restarted server knows its earlier
    /// cookies and unstable writes are void.
    boot: u64,
}

/// The first inode number a restarted daemon's macOS mount hands out: the
/// time in milliseconds times 1024, so no earlier daemon (which started
/// earlier and would need over a million new files a second to catch up)
/// numbered another file the same. Below 2^53 until the 23rd century, so it
/// survives any JSON reader.
pub fn ino_floor() -> u64 {
    crate::now_ms().saturating_mul(1024)
}

/// A generation no other server in this process has had: the time in
/// milliseconds, raised past the last one handed out.
fn next_generation() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let mut last = LAST.load(Ordering::SeqCst);
    loop {
        let next = now.max(last + 1);
        match LAST.compare_exchange(last, next, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return next,
            Err(seen) => last = seen,
        }
    }
}

fn stat(e: Error) -> nfsstat3 {
    match errno(&e) {
        libc_errno::ENOENT => nfsstat3::NFS3ERR_NOENT,
        libc_errno::EACCES => nfsstat3::NFS3ERR_ACCES,
        libc_errno::EEXIST => nfsstat3::NFS3ERR_EXIST,
        libc_errno::ENOTEMPTY => nfsstat3::NFS3ERR_NOTEMPTY,
        libc_errno::EINVAL => nfsstat3::NFS3ERR_INVAL,
        libc_errno::ENOTDIR => nfsstat3::NFS3ERR_NOTDIR,
        libc_errno::EISDIR => nfsstat3::NFS3ERR_ISDIR,
        _ => nfsstat3::NFS3ERR_IO,
    }
}

fn name(f: &filename3) -> std::result::Result<String, nfsstat3> {
    String::from_utf8(f.0.clone()).map_err(|_| nfsstat3::NFS3ERR_INVAL)
}

fn time(ms: u64) -> nfstime3 {
    nfstime3 {
        seconds: (ms / 1000) as u32,
        nseconds: ((ms % 1000) * 1_000_000) as u32,
    }
}

impl NfsFs {
    /// The entry at `path`, whose first component may be a per-mount export
    /// name (see [`EXPORT_PREFIX`]).
    async fn resolve(&self, path: &[u8]) -> std::result::Result<fileid3, nfsstat3> {
        let mut parts = path.split(|&b| b == b'/').filter(|p| !p.is_empty());
        let mut rest = parts.clone();
        if parts
            .next()
            .is_some_and(|p| p.starts_with(EXPORT_PREFIX.as_bytes()))
        {
            rest = parts;
        }
        let mut id = self.root_dir();
        for part in rest {
            id = self.lookup(id, &part.into()).await?;
        }
        Ok(id)
    }

    /// Runs one operation on the filesystem within [`OP_DEADLINE`]: a
    /// store that does not answer (sync stalled) fails the request with
    /// EIO instead of leaving the kernel's client waiting.
    async fn op<T, F, Fut>(&self, what: &'static str, f: F) -> std::result::Result<T, nfsstat3>
    where
        T: Send + 'static,
        F: FnOnce(Arc<Vfs>) -> Fut,
        Fut: std::future::Future<Output = Result<T>> + Send + 'static,
    {
        crate::vfs::bounded(OP_DEADLINE, what, f(self.vfs.clone()))
            .await
            .map_err(|e| {
                tracing::debug!(op = what, error = %e, "nfs: answered with an error");
                stat(e)
            })
    }

    /// The file system id this server reports: distinct per server, and
    /// below 2^31. The generation itself (milliseconds since 1970, past
    /// 2^40) made the Windows NFS client refuse every rename on the mount
    /// as a move to another drive (ERROR_NOT_SAME_DEVICE) without asking
    /// the server, as if it keeps the fsid in 32 bits in one place and 64
    /// in another.
    fn fsid(&self) -> u64 {
        self.key.generation % 0x7fff_fff0 + 1
    }

    fn fattr(&self, a: &Attr) -> fattr3 {
        let mode = match (a.is_dir, a.writable, self.shared) {
            (true, true, true) => 0o777,
            (true, true, false) => 0o755,
            (true, false, _) => 0o555,
            (false, true, true) => 0o666,
            (false, true, false) => 0o644,
            (false, false, _) => 0o444,
        };
        fattr3 {
            ftype: if a.is_dir {
                ftype3::NF3DIR
            } else {
                ftype3::NF3REG
            },
            mode,
            nlink: if a.is_dir { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            size: a.size,
            used: a.size,
            rdev: specdata3::default(),
            fsid: self.fsid(),
            fileid: a.ino,
            atime: time(a.mtime_ms),
            mtime: time(a.mtime_ms),
            ctime: time(a.mtime_ms),
        }
    }
}

#[async_trait::async_trait]
impl NFSFileSystem for NfsFs {
    fn capabilities(&self) -> VFSCapabilities {
        VFSCapabilities::ReadWrite
    }

    fn root_dir(&self) -> fileid3 {
        crate::vfs::ROOT
    }

    /// MOUNT's path: `/<mount key>`, then the path the client asked for.
    async fn path_to_id(&self, path: &[u8]) -> std::result::Result<fileid3, nfsstat3> {
        let path = path.strip_prefix(b"/").unwrap_or(path);
        let end = path.iter().position(|&b| b == b'/').unwrap_or(path.len());
        let (key, rest) = path.split_at(end);
        if !same_key(key, self.mount_key.as_bytes()) {
            tracing::warn!("nfs: refused a mount that did not come through the gate");
            return Err(nfsstat3::NFS3ERR_ACCES);
        }
        self.resolve(rest).await
    }

    /// `[generation: u64][inode: u64][secret]`, 48 of NFSv3's 64 bytes.
    fn id_to_fh(&self, id: fileid3) -> nfs_fh3 {
        let mut data = Vec::with_capacity(16 + self.key.secret.len());
        data.extend_from_slice(&self.key.generation.to_le_bytes());
        data.extend_from_slice(&id.to_le_bytes());
        data.extend_from_slice(self.key.secret.as_bytes());
        nfs_fh3 { data }
    }

    fn fh_to_id(&self, fh: &nfs_fh3) -> std::result::Result<fileid3, nfsstat3> {
        let (Some(generation), Some(id), Some(secret)) =
            (fh.data.get(..8), fh.data.get(8..16), fh.data.get(16..))
        else {
            return Err(nfsstat3::NFS3ERR_BADHANDLE);
        };
        let generation = u64::from_le_bytes(generation.try_into().expect("8 bytes"));
        match generation.cmp(&self.key.generation) {
            // Another server's handle (an earlier view, or a restart).
            std::cmp::Ordering::Less => Err(nfsstat3::NFS3ERR_STALE),
            std::cmp::Ordering::Greater => Err(nfsstat3::NFS3ERR_BADHANDLE),
            std::cmp::Ordering::Equal if !same_key(secret, self.key.secret.as_bytes()) => {
                Err(nfsstat3::NFS3ERR_BADHANDLE)
            }
            std::cmp::Ordering::Equal => {
                let id = u64::from_le_bytes(id.try_into().expect("8 bytes"));
                // Same key, inode unknown: a handle from before this
                // daemon restarted (the root stays valid, the rest is
                // looked up again).
                if self.vfs.knows(id) {
                    Ok(id)
                } else {
                    Err(nfsstat3::NFS3ERR_STALE)
                }
            }
        }
    }

    fn serverid(&self) -> cookieverf3 {
        self.boot.to_le_bytes()
    }

    async fn lookup(
        &self,
        dirid: fileid3,
        filename: &filename3,
    ) -> std::result::Result<fileid3, nfsstat3> {
        let n = name(filename)?;
        if n == "." {
            return Ok(dirid);
        }
        if n == ".." {
            let key = self.vfs.key_of(dirid).map_err(stat)?;
            let parent = parent_key(&key);
            if parent.is_empty() {
                return Ok(crate::vfs::ROOT);
            }
            return self
                .op(
                    "lookup",
                    move |v| async move { v.lookup_path(&parent).await },
                )
                .await
                .map(|a| a.ino);
        }
        self.op("lookup", move |v| async move { v.lookup(dirid, &n).await })
            .await
            .map(|a| a.ino)
    }

    async fn getattr(&self, id: fileid3) -> std::result::Result<fattr3, nfsstat3> {
        self.op("getattr", move |v| async move { v.getattr(id).await })
            .await
            .map(|a| self.fattr(&a))
    }

    async fn setattr(&self, id: fileid3, setattr: sattr3) -> std::result::Result<fattr3, nfsstat3> {
        let a = match setattr.size {
            set_size3::size(s) => {
                self.op("setattr", move |v| async move { v.truncate(id, s).await })
                    .await?
            }
            set_size3::Void => {
                self.op("setattr", move |v| async move { v.getattr(id).await })
                    .await?
            }
        };
        Ok(self.fattr(&a))
    }

    async fn read(
        &self,
        id: fileid3,
        offset: u64,
        count: u32,
    ) -> std::result::Result<(Vec<u8>, bool), nfsstat3> {
        // A client may ask for 4 GiB in one call; a short answer is a valid
        // one, and it asks again for the rest.
        let count = u64::from(count.min(IO_SIZE));
        self.op(
            "read",
            move |v| async move { v.read(id, offset, count).await },
        )
        .await
    }

    async fn write(
        &self,
        id: fileid3,
        offset: u64,
        data: &[u8],
    ) -> std::result::Result<fattr3, nfsstat3> {
        let data = data.to_vec();
        self.op(
            "write",
            move |v| async move { v.write(id, offset, &data).await },
        )
        .await
        .map(|a| self.fattr(&a))
    }

    async fn create(
        &self,
        dirid: fileid3,
        filename: &filename3,
        attr: sattr3,
    ) -> std::result::Result<(fileid3, fattr3), nfsstat3> {
        let n = name(filename)?;
        let size = match attr.size {
            set_size3::size(s) => Some(s),
            set_size3::Void => None,
        };
        let a = self
            .op("create", move |v| async move {
                // Without a size, a file that is there keeps its content: the
                // client asked for the file, not for an empty one.
                if size.is_none()
                    && let Some(a) = existing(&v, dirid, &n).await?
                    && !a.is_dir
                {
                    return Ok(a);
                }
                let a = v.create(dirid, &n).await?;
                match size {
                    Some(s) if s > 0 => v.truncate(a.ino, s).await,
                    _ => Ok(a),
                }
            })
            .await?;
        Ok((a.ino, self.fattr(&a)))
    }

    async fn create_exclusive(
        &self,
        dirid: fileid3,
        filename: &filename3,
    ) -> std::result::Result<fileid3, nfsstat3> {
        let n = name(filename)?;
        self.op("create", move |v| async move {
            if existing(&v, dirid, &n).await?.is_some() {
                return Err(Error::Precondition(format!("{n} exists")));
            }
            v.create(dirid, &n).await
        })
        .await
        .map(|a| a.ino)
    }

    async fn mkdir(
        &self,
        dirid: fileid3,
        dirname: &filename3,
    ) -> std::result::Result<(fileid3, fattr3), nfsstat3> {
        let n = name(dirname)?;
        let a = self
            .op("mkdir", move |v| async move { v.mkdir(dirid, &n).await })
            .await?;
        Ok((a.ino, self.fattr(&a)))
    }

    async fn remove(
        &self,
        dirid: fileid3,
        filename: &filename3,
    ) -> std::result::Result<(), nfsstat3> {
        let n = name(filename)?;
        self.op("remove", move |v| async move {
            let a = v.lookup(dirid, &n).await?;
            if a.is_dir {
                v.rmdir(dirid, &n).await
            } else {
                v.unlink(dirid, &n).await
            }
        })
        .await
    }

    async fn rename(
        &self,
        from_dirid: fileid3,
        from_filename: &filename3,
        to_dirid: fileid3,
        to_filename: &filename3,
    ) -> std::result::Result<(), nfsstat3> {
        let (from, to) = (name(from_filename)?, name(to_filename)?);
        self.op("rename", move |v| async move {
            v.rename(from_dirid, &from, to_dirid, &to).await
        })
        .await
    }

    async fn readdir(
        &self,
        dirid: fileid3,
        start_after: fileid3,
        max_entries: usize,
    ) -> std::result::Result<ReadDirResult, nfsstat3> {
        let all = self
            .op("readdir", move |v| async move { v.readdir(dirid).await })
            .await?;
        let rest = crate::listing::after(all, start_after);
        let end = rest.len() <= max_entries;
        let entries = rest
            .iter()
            .take(max_entries)
            .map(|(n, a)| DirEntry {
                fileid: a.ino,
                name: n.as_bytes().into(),
                attr: self.fattr(a),
            })
            .collect();
        Ok(ReadDirResult { entries, end })
    }

    async fn symlink(
        &self,
        _dirid: fileid3,
        _linkname: &filename3,
        _symlink: &nfspath3,
        _attr: &sattr3,
    ) -> std::result::Result<(fileid3, fattr3), nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }

    async fn readlink(&self, _id: fileid3) -> std::result::Result<nfspath3, nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }

    async fn fsinfo(&self, root_fileid: fileid3) -> std::result::Result<fsinfo3, nfsstat3> {
        let attr = self.getattr(root_fileid).await?;
        Ok(fsinfo3 {
            obj_attributes: nfsserve::nfs::post_op_attr::attributes(attr),
            rtmax: IO_SIZE,
            rtpref: IO_SIZE,
            rtmult: 4096,
            wtmax: IO_SIZE,
            wtpref: IO_SIZE,
            wtmult: 4096,
            dtpref: 64 * 1024,
            maxfilesize: 5 * 1024 * 1024 * 1024 * 1024,
            time_delta: nfstime3 {
                seconds: 0,
                nseconds: 1_000_000,
            },
            properties: nfsserve::nfs::FSF_HOMOGENEOUS | nfsserve::nfs::FSF_CANSETTIME,
        })
    }
}

fn parent_key(key: &str) -> String {
    let k = key.trim_end_matches('/');
    match k.rfind('/') {
        Some(i) => k[..=i].to_string(),
        None => String::new(),
    }
}

/// The name of the host server's socket, in a folder of its own.
#[cfg(unix)]
const SOCKET: &str = "sock";

/// Where the server of the mount kept in `state` listens: beside its state,
/// or in this user's temporary folder when that path does not fit a socket
/// address or a `mount_nfs` option.
#[cfg(unix)]
fn socket_path(state: &Path) -> std::io::Result<PathBuf> {
    use sha2::Digest as _;
    // `sun_path` on macOS, with its NUL.
    const MAX: usize = 104;
    let state = std::path::absolute(state)?;
    let path = state.join("nfs").join(SOCKET);
    if path
        .to_str()
        .is_some_and(|p| p.len() < MAX && !p.contains([',', '<', '>']))
    {
        return Ok(path);
    }
    let id = hex::encode(sha2::Sha256::digest(state.as_os_str().as_encoded_bytes()));
    Ok(std::env::temp_dir()
        .join(format!("cua-volume-{}", &id[..16]))
        .join(SOCKET))
}

/// Makes `dir` a folder only this user can enter. The folder is checked and
/// changed through one descriptor, and a link in its place is refused: no
/// other folder is ever changed.
#[cfg(unix)]
fn private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{
        DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
    };
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    // One that was there already may be another user's, or a link.
    let folder = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)
        .map_err(|e| std::io::Error::new(e.kind(), format!("{}: {e}", dir.display())))?;
    // SAFETY: geteuid never fails.
    if folder.metadata()?.uid() != unsafe { libc::geteuid() } {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{} is not this user's folder", dir.display()),
        ));
    }
    folder.set_permissions(std::fs::Permissions::from_mode(0o700))
}

/// Listens at `path`, in place of a socket a crashed daemon left. While
/// another daemon still answers there, waits a little for it to stop.
#[cfg(unix)]
async fn listen(path: &Path) -> std::io::Result<UnixListener> {
    let dir = path.parent().unwrap_or(Path::new("/"));
    cua_home::guard_write(dir)?;
    private_dir(dir)?;
    // From here on only this user changes what is in the folder, so this
    // holds for the connect and the bind below.
    cua_home::guard_write(path)?;
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{} is a link", path.display()),
        ));
    }
    let mut tries = 0;
    while UnixStream::connect(path).await.is_ok() {
        tries += 1;
        if tries == 20 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                "another Cua daemon is serving this volume",
            ));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => UnixListener::bind(path),
    }
}

/// Takes the kernel's connections on `listener` through `gate`, for calls
/// `owner` or root makes, and closes everyone else's.
#[cfg(unix)]
async fn accept_kernel(listener: UnixListener, gate: Gate, owner: u32) {
    const KERNEL: u32 = 0;
    let mut clients = JoinSet::new();
    loop {
        while clients.try_join_next().is_some() {}
        let client = match listener.accept().await {
            Ok((c, _)) => c,
            Err(e) => {
                tracing::warn!(error = %e, "nfs: could not take a connection");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        match client.peer_cred().map(|c| c.uid()) {
            Ok(KERNEL) => {
                let gate = gate.clone();
                clients.spawn(async move {
                    if let Err(e) = gate.relay(client, Some(owner)).await {
                        tracing::debug!(error = %e, "nfs: a connection ended");
                    }
                });
            }
            Ok(uid) => tracing::info!(uid, "nfs: refused a connection from a program"),
            Err(e) => tracing::warn!(error = %e, "nfs: refused an unknown connection"),
        }
    }
}

/// Where this machine's mount reaches its server.
#[cfg(unix)]
struct Front {
    socket: PathBuf,
    accept: tokio::task::JoinHandle<()>,
}

#[cfg(unix)]
impl Drop for Front {
    /// The file goes while the socket still answers: once it does not, the
    /// next daemon may have put its own there.
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket);
        self.accept.abort();
    }
}

/// The user and group this process runs as.
fn owner() -> (u32, u32) {
    #[cfg(unix)]
    // SAFETY: getuid/getgid never fail.
    return unsafe { (libc::getuid(), libc::getgid()) };
    #[cfg(not(unix))]
    (0, 0)
}

/// A running NFS server for one [`Vfs`].
pub struct NfsServer {
    key: HandleKey,
    vfs: Arc<Vfs>,
    gate: Gate,
    /// `None` for a guest's server.
    #[cfg(unix)]
    front: Option<Front>,
    /// The streams made by [`NfsServer::connect`].
    streams: Mutex<JoinSet<()>>,
    /// nfsserve, behind `gate`.
    server: tokio::task::JoinHandle<()>,
    uploader: tokio::task::JoinHandle<()>,
}

impl std::fmt::Debug for NfsServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NfsServer").field("vfs", &self.vfs).finish()
    }
}

impl NfsServer {
    /// Serves this machine's mount of `vfs`, whose state is kept in the
    /// folder `state`, with file handles of `key`. Only the kernel's NFS
    /// client can connect, and only for this process's user and root. A
    /// restarted daemon with the same `state` and `key` serves the mount
    /// the previous one left: the kernel reconnects, the root handle is
    /// valid again and any other handle it cached is stale (looked up
    /// again), so the mount keeps working. Call
    /// [`Vfs::start_inos_above`] with [`ino_floor`] on `vfs` first, so a
    /// cached handle never names another file.
    #[cfg(unix)]
    pub async fn start_host(vfs: Arc<Vfs>, state: &Path, key: HandleKey) -> Result<NfsServer> {
        let failed = |e: std::io::Error| Error::Backend(format!("nfs listen: {e}"));
        let socket = socket_path(state).map_err(failed)?;
        let listener = listen(&socket).await.map_err(failed)?;
        let mut server = Self::start_with(vfs, false, key).await?;
        let accept = tokio::spawn(accept_kernel(listener, server.gate.clone(), owner().0));
        server.front = Some(Front { socket, accept });
        Ok(server)
    }

    /// Serves a Space's view for its guest, over streams made by
    /// [`NfsServer::connect`]. The guest's NFS client is
    /// not the host's user (Windows mounts anonymously, as uid -2), so
    /// writable entries carry the write bits for everyone: its client
    /// would refuse a write on its own otherwise. The access rules stay
    /// here, and refuse what the view may not write.
    pub async fn start_for_guest(vfs: Arc<Vfs>) -> Result<NfsServer> {
        Self::start_with(vfs, true, HandleKey::new()).await
    }

    async fn start_with(vfs: Arc<Vfs>, shared: bool, key: HandleKey) -> Result<NfsServer> {
        let (uid, gid) = owner();
        let mount_key: Arc<str> = random_key().into();
        let fs = NfsFs {
            vfs: vfs.clone(),
            uid,
            gid,
            shared,
            key: key.clone(),
            mount_key: mount_key.clone(),
            boot: next_generation(),
        };
        let listener = NFSTcpListener::bind("127.0.0.1:0", fs)
            .await
            .map_err(|e| Error::Backend(format!("nfs listen: {e}")))?;
        let gate = Gate {
            port: listener.get_listen_port(),
            mount_key,
        };
        let server = tokio::spawn(async move {
            let _ = listener.handle_forever().await;
        });
        let v = vfs.clone();
        let uploader = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                v.upload_idle().await;
            }
        });
        Ok(NfsServer {
            key,
            vfs,
            gate,
            #[cfg(unix)]
            front: None,
            streams: Mutex::default(),
            server,
            uploader,
        })
    }

    /// A new stream to this server, for a client this process vouches for.
    pub async fn connect(&self) -> std::io::Result<TcpStream> {
        let (client, far) = crate::loopback::pair().await?;
        let gate = self.gate.clone();
        let mut streams = self.streams.lock().unwrap();
        while streams.try_join_next().is_some() {}
        streams.spawn(async move {
            if let Err(e) = gate.relay(far, None).await {
                tracing::debug!(error = %e, "nfs: a guest's connection ended");
            }
        });
        Ok(client)
    }

    /// What every file handle this server hands out carries.
    pub fn handle_key(&self) -> &HandleKey {
        &self.key
    }

    pub fn vfs(&self) -> &Arc<Vfs> {
        &self.vfs
    }

    /// What `mount_nfs` takes to mount this server on this machine: its
    /// options and the source. `None` for a guest's server.
    #[cfg(unix)]
    pub fn mount_args(&self) -> Option<(String, String)> {
        let socket = self.front.as_ref()?.socket.display();
        Some((
            format!(
                "proto=ticotsord,port={socket},mountport={socket},vers=3,nolocks,locallocks,rsize={IO_SIZE},wsize={IO_SIZE},readahead=16,actimeo=1,soft,timeo=100,retrans=3,intr,noowners"
            ),
            format!("<{socket}>:/"),
        ))
    }

    /// Whether `source`, as the mount table has it, is this server's mount
    /// or one an earlier daemon with the same state left. Those before the
    /// socket mounted a loopback port's root. Nothing else on this machine
    /// is: another export of a local NFS server and the socket of another
    /// cua home are someone else's mounts, which are never unmounted.
    #[cfg(unix)]
    pub fn is_mount_source(&self, source: &str) -> bool {
        const BEFORE_SOCKETS: &str = "127.0.0.1:/";
        self.mount_args()
            .is_some_and(|(_, own)| source == own || source == BEFORE_SOCKETS)
    }

    /// Uploads what is pending and stops serving.
    pub async fn stop(mut self) -> Result<()> {
        self.uploader.abort();
        let r = self.vfs.flush_all().await;
        #[cfg(unix)]
        drop(self.front.take());
        self.streams.get_mut().unwrap().abort_all();
        self.server.abort();
        let _ = (&mut self.server).await;
        r
    }
}

impl Drop for NfsServer {
    fn drop(&mut self) {
        self.server.abort();
        self.uploader.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::ROOT;
    use crate::{Context, Drive};

    fn fs(dir: &std::path::Path, ctx: Context, sub: &str) -> NfsFs {
        let drive = Drive::open_local(&dir.join("home"));
        NfsFs {
            vfs: Vfs::new(&drive, ctx, None, None, &dir.join(sub)).unwrap(),
            uid: 0,
            gid: 0,
            shared: true,
            key: HandleKey::new(),
            mount_key: random_key().into(),
            boot: next_generation(),
        }
    }

    /// Two servers in one process (the user's view, then a Space's) never
    /// share a file handle: a guest's NFS client that keeps its caches
    /// across mounts (Windows does) would otherwise list the earlier view.
    #[tokio::test]
    async fn each_server_has_its_own_file_handles() {
        let dir = tempfile::tempdir().unwrap();
        let user = fs(dir.path(), Context::user(), "u");
        let space = fs(dir.path(), Context::space("local:lab"), "s");
        let root = user.root_dir();
        assert_eq!(root, space.root_dir());
        let (a, b) = (user.id_to_fh(root), space.id_to_fh(root));
        assert_ne!(a.data, b.data, "the same file, different handles");
        assert_ne!(user.serverid(), space.serverid());
        let code = |r: std::result::Result<fileid3, nfsstat3>| r.map_err(|e| e as u32);
        assert_eq!(code(user.fh_to_id(&a)), Ok(root));
        assert_eq!(code(space.fh_to_id(&b)), Ok(root));
        // The later server refuses the earlier one's handles as stale, and
        // the earlier one never takes a later one's.
        let (stale, bad) = (
            nfsstat3::NFS3ERR_STALE as u32,
            nfsstat3::NFS3ERR_BADHANDLE as u32,
        );
        assert_eq!(code(space.fh_to_id(&a)), Err(stale));
        assert_eq!(code(user.fh_to_id(&b)), Err(bad));
        assert_eq!(
            code(user.fh_to_id(&nfs_fh3 {
                data: vec![1, 2, 3]
            })),
            Err(bad)
        );
        // Any per-mount export name mounts the root; the rest of the path
        // resolves as usual.
        for p in ["/", "", "/cua-volume-vol-abc", "/cua-volume-x/", "/."] {
            assert_eq!(code(space.resolve(p.as_bytes()).await), Ok(root), "{p}");
        }
        let spaces = code(space.resolve(b"/cua-volume-vol-abc/spaces").await).unwrap();
        assert_eq!(code(space.resolve(b"/spaces").await), Ok(spaces));
        assert_ne!(spaces, root);
        assert_eq!(
            code(space.resolve(b"/cua-volume-x/agents").await),
            Err(nfsstat3::NFS3ERR_NOENT as u32),
            "a Space's view has no agents/"
        );
        // A rename within one directory, reached through a per-mount export
        // and through `/`.
        for (export, from, to) in [
            (
                "/cua-volume-0123abcd/spaces/local-lab",
                "out.txt",
                "done.txt",
            ),
            ("/spaces/local-lab", "done.txt", "final.txt"),
        ] {
            let dir = code(space.resolve(export.as_bytes()).await).unwrap();
            if from == "out.txt" {
                let (f, _) = space
                    .create(dir, &b"out.txt".to_vec().into(), sattr3::default())
                    .await
                    .map_err(|e| e as u32)
                    .unwrap();
                space
                    .write(f, 0, b"from the guest")
                    .await
                    .map_err(|e| e as u32)
                    .unwrap();
            }
            space
                .rename(
                    dir,
                    &from.as_bytes().to_vec().into(),
                    dir,
                    &to.as_bytes().to_vec().into(),
                )
                .await
                .map_err(|e| e as u32)
                .unwrap();
            assert!(
                space
                    .lookup(dir, &from.as_bytes().to_vec().into())
                    .await
                    .is_err()
            );
            let f = code(space.lookup(dir, &to.as_bytes().to_vec().into()).await).unwrap();
            assert_eq!(
                space.read(f, 0, 100).await.map_err(|e| e as u32).unwrap().0,
                b"from the guest"
            );
        }
        let fsid = |f: &NfsFs, a: &Attr| f.fattr(a).fsid;
        let attr = user.vfs.getattr(root).await.unwrap();
        assert_ne!(fsid(&user, &attr), fsid(&space, &attr));
        assert!(fsid(&user, &attr) < 1 << 31 && fsid(&space, &attr) < 1 << 31);
    }

    /// A restarted daemon's server for this machine's mount keeps the
    /// generation: the kernel's root handle is valid again, a handle for
    /// any other file the previous daemon numbered is stale (looked up
    /// again, never another file), and the verifier changes so cookies and
    /// writes from before are void.
    #[tokio::test]
    async fn a_restarted_host_server_takes_the_root_handle_back() {
        let dir = tempfile::tempdir().unwrap();
        let key = HandleKey::new();
        let host = |sub: &str| {
            let mut f = fs(dir.path(), Context::user(), sub);
            f.key = key.clone();
            f.vfs.start_inos_above(ino_floor());
            f
        };
        let code = |r: std::result::Result<fileid3, nfsstat3>| r.map_err(|e| e as u32);
        let before = host("a");
        let public = code(before.resolve(b"/public").await).unwrap();
        assert!(public > ino_floor() - 1_000_000, "numbered above the floor");
        let (root_fh, public_fh) = (before.id_to_fh(ROOT), before.id_to_fh(public));
        std::thread::sleep(Duration::from_millis(5));
        let after = host("b");
        assert_eq!(code(after.fh_to_id(&root_fh)), Ok(ROOT));
        assert_eq!(
            code(after.fh_to_id(&public_fh)),
            Err(nfsstat3::NFS3ERR_STALE as u32)
        );
        let again = code(after.resolve(b"/public").await).unwrap();
        assert!(again > public, "a new number, never an earlier one");
        assert_eq!(code(after.fh_to_id(&after.id_to_fh(again))), Ok(again));
        assert_ne!(before.serverid(), after.serverid());
        let attr = after.vfs.getattr(ROOT).await.unwrap();
        assert_eq!(
            before.fattr(&attr).fsid,
            after.fattr(&attr).fsid,
            "same fsid"
        );
    }

    /// The host's socket is in a folder only its user can enter, one server
    /// at a time, and there again after a crash or a stop.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_host_server_keeps_its_socket() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("volume");
        let start = async || {
            let vfs = fs(dir.path(), Context::user(), "v").vfs;
            NfsServer::start_host(vfs, &state, HandleKey::new()).await
        };
        let socket = socket_path(&state).unwrap();
        let folder = socket.parent().unwrap();
        // One left open to others is closed to them.
        std::fs::create_dir_all(folder).unwrap();
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o777)).unwrap();
        let first = start().await.unwrap();
        let mode = std::fs::metadata(folder).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        let (options, source) = first.mount_args().unwrap();
        let at = socket.display();
        assert_eq!(source, format!("<{at}>:/"));
        assert!(first.is_mount_source(&source));
        assert!(
            options.contains(&format!("port={at},mountport={at},")),
            "{options}"
        );
        let e = start().await.unwrap_err();
        assert!(e.to_string().contains("another Cua daemon"), "{e}");
        assert!(UnixStream::connect(&socket).await.is_ok(), "still served");
        first.stop().await.unwrap();
        assert!(!socket.exists());
        // A crash leaves the file.
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        assert!(socket.exists());
        let old = start().await.unwrap();
        // The next daemon waits for this one, and keeps its own socket.
        let (next, stopped) = tokio::join!(start(), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            old.stop().await
        });
        stopped.unwrap();
        let next = next.unwrap();
        assert!(UnixStream::connect(&socket).await.is_ok(), "served again");
        next.stop().await.unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_socket_path_always_fits() {
        let short = Path::new("/home/ada/.cua/volume");
        assert_eq!(
            socket_path(short).unwrap(),
            Path::new("/home/ada/.cua/volume/nfs/sock")
        );
        let long = PathBuf::from(format!("/{}", "x".repeat(120)));
        for state in [long.as_path(), Path::new("/a,b/volume")] {
            let p = socket_path(state).unwrap();
            assert!(p.starts_with(std::env::temp_dir()), "{p:?}");
            assert_eq!(p, socket_path(state).unwrap(), "the same every start");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_this_homes_mounts_are_known() {
        let dir = tempfile::tempdir().unwrap();
        let start = async |home: &str| {
            let vfs = fs(dir.path(), Context::user(), home).vfs;
            NfsServer::start_host(vfs, &dir.path().join(home), HandleKey::new())
                .await
                .unwrap()
        };
        let (mine, other) = (start("a").await, start("b").await);
        let source = |s: &NfsServer| s.mount_args().unwrap().1;
        assert!(mine.is_mount_source(&source(&mine)));
        assert!(mine.is_mount_source("127.0.0.1:/"), "an older daemon's");
        for foreign in [
            source(&other).as_str(),
            "</home/ada/.cua/volume/nfs/sock>:/",
            "</tmp/sock>:/",
            "127.0.0.1:/other-export",
            "127.0.0.1:/cua-volume-ab",
            "127.0.0.1:",
            "localhost:/",
            "nas.local:/share",
            "/dev/disk3s1",
            "",
        ] {
            assert!(!mine.is_mount_source(foreign), "{foreign}");
        }
        // A guest's server is never mounted here.
        let vfs = fs(dir.path(), Context::user(), "g").vfs;
        let guest = NfsServer::start_for_guest(vfs).await.unwrap();
        assert!(!guest.is_mount_source("127.0.0.1:/"));
    }

    /// A link where the socket or its folder belongs is refused, and what it
    /// points to is left as it was.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_to_the_socket_or_its_folder_is_refused() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let dir = tempfile::tempdir().unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let theirs = dir.path().join("theirs");
        std::fs::create_dir(&theirs).unwrap();
        std::fs::set_permissions(&theirs, std::fs::Permissions::from_mode(0o755)).unwrap();
        let folder = dir.path().join("nfs");
        symlink(&theirs, &folder).unwrap();
        assert!(private_dir(&folder).is_err());
        assert!(listen(&folder.join(SOCKET)).await.is_err());
        assert_eq!(mode(&theirs), 0o755);
        assert_eq!(std::fs::read_dir(&theirs).unwrap().count(), 0);
        // Neither is a file, or a link to nothing.
        let file = dir.path().join("file");
        std::fs::write(&file, b"kept").unwrap();
        assert!(private_dir(&file).is_err());
        let dangling = dir.path().join("dangling");
        symlink(dir.path().join("nothing"), &dangling).unwrap();
        assert!(private_dir(&dangling).is_err());
        assert!(!dir.path().join("nothing").exists());

        // A link for the socket: to a file, to nothing, to a live socket.
        let folder = dir.path().join("own");
        std::fs::create_dir(&folder).unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o777)).unwrap();
        let live = dir.path().join("live");
        let _live = UnixListener::bind(&live).unwrap();
        let socket = folder.join(SOCKET);
        for to in [&file, &dir.path().join("nothing"), &live] {
            symlink(to, &socket).unwrap();
            let e = listen(&socket).await.unwrap_err();
            assert!(e.to_string().contains("is a link"), "{e}");
            assert_eq!(
                mode(&folder),
                0o700,
                "closed before the socket is looked at"
            );
            assert_eq!(std::fs::read_link(&socket).unwrap(), *to);
            std::fs::remove_file(&socket).unwrap();
        }
        assert_eq!(std::fs::read(&file).unwrap(), b"kept");
        listen(&socket).await.unwrap();
    }

    #[test]
    fn keys_compare_whole() {
        assert!(same_key(b"", b"") && same_key(b"abc", b"abc"));
        for other in [&b"abd"[..], b"xbc", b"ab", b"abcd", b""] {
            assert!(!same_key(b"abc", other), "{other:?}");
        }
    }

    /// The port nfsserve itself listens on is no way in: it mounts nothing
    /// without the key, and a handle has to carry the secret.
    #[tokio::test]
    async fn the_server_behind_the_gate_answers_no_one_else() {
        use crate::nfs_gate::testing::{getattr, mount};
        let dir = tempfile::tempdir().unwrap();
        let vfs = fs(dir.path(), Context::user(), "v").vfs;
        let server = NfsServer::start_for_guest(vfs).await.unwrap();
        let me = Some(owner().0);
        let mut guest = server.connect().await.unwrap();
        let root = mount(&mut guest, me, "/").await.unwrap();
        assert_eq!(getattr(&mut guest, me, &root).await, Some(0));

        let behind = (std::net::Ipv4Addr::LOCALHOST, server.gate.port);
        let mut other = TcpStream::connect(behind).await.unwrap();
        for path in [
            "/",
            "/cua-volume-ab",
            "/public",
            &format!("/{}", random_key()),
        ] {
            assert!(mount(&mut other, me, path).await.is_err(), "{path}");
        }
        let bad = Some(nfsstat3::NFS3ERR_BADHANDLE as u32);
        let mut guessed = root.clone();
        *guessed.last_mut().unwrap() ^= 1;
        assert_eq!(getattr(&mut other, me, &guessed).await, bad);
        assert_eq!(getattr(&mut other, me, &root[..16]).await, bad);
        server.stop().await.unwrap();
    }

    /// The host's socket hangs up on a program, even one of the same user:
    /// it goes through the mount like everyone else.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_host_socket_takes_only_the_kernels_client() {
        use crate::nfs_gate::testing::{GETATTR, NFS, ask, call};
        if owner().0 == 0 {
            eprintln!("skipped: root's sockets look like the kernel's");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let vfs = fs(dir.path(), Context::user(), "v").vfs;
        let server = NfsServer::start_host(vfs, &dir.path().join("s"), HandleKey::new())
            .await
            .unwrap();
        let socket = &server.front.as_ref().unwrap().socket;
        for uid in [owner().0, 0] {
            let mut s = UnixStream::connect(socket).await.unwrap();
            let got = ask(&mut s, &call(1, NFS, GETATTR, Some(uid), &[])).await;
            assert!(got.is_err(), "{got:?}");
        }
    }

    /// On the kernel's own connection, another user's calls are refused and
    /// the connection goes on.
    #[tokio::test]
    async fn another_users_calls_are_refused() {
        use crate::nfs_gate::testing::{getattr, mount};
        let dir = tempfile::tempdir().unwrap();
        let vfs = fs(dir.path(), Context::user(), "v").vfs;
        let server = NfsServer::start_for_guest(vfs).await.unwrap();
        let (mut kernel, far) = crate::loopback::pair().await.unwrap();
        let gate = server.gate.clone();
        tokio::spawn(async move { gate.relay(far, Some(501)).await });
        // macOS mounts as root for any user...
        let root = mount(&mut kernel, Some(0), "/").await.unwrap();
        // ...and then asks as them.
        assert_eq!(getattr(&mut kernel, Some(502), &root).await, None);
        assert_eq!(getattr(&mut kernel, None, &root).await, None);
        assert_eq!(getattr(&mut kernel, Some(501), &root).await, Some(0));
        assert_eq!(getattr(&mut kernel, Some(0), &root).await, Some(0));
    }

    /// A rename that fails leaves the file it would have replaced.
    #[tokio::test]
    async fn a_failed_rename_keeps_the_target() {
        let dir = tempfile::tempdir().unwrap();
        let fs = fs(dir.path(), Context::user(), "v");
        let public = fs.resolve(b"/public").await.map_err(|e| e as u32).unwrap();
        let name = |n: &str| filename3::from(n.as_bytes().to_vec());
        for (n, body) in [("a.txt", "one"), ("b.txt", "two")] {
            let made = fs.create(public, &name(n), sattr3::default()).await;
            let (f, _) = made.map_err(|e| e as u32).unwrap();
            let wrote = fs.write(f, 0, body.as_bytes()).await;
            wrote.map_err(|e| e as u32).unwrap();
            fs.vfs.flush_all().await.unwrap();
        }
        let missing = fs
            .rename(public, &name("nope.txt"), public, &name("b.txt"))
            .await;
        assert_eq!(
            missing.map_err(|e| e as u32),
            Err(nfsstat3::NFS3ERR_NOENT as u32)
        );
        let read = async || {
            let f = fs.lookup(public, &name("b.txt")).await;
            let f = f.map_err(|e| e as u32).unwrap();
            fs.read(f, 0, 10).await.map_err(|e| e as u32).unwrap().0
        };
        assert_eq!(read().await, b"two");
        // A plain rename still replaces.
        let done = fs
            .rename(public, &name("a.txt"), public, &name("b.txt"))
            .await;
        done.map_err(|e| e as u32).unwrap();
        assert_eq!(read().await, b"one");
    }

    /// A store that never answers: the other computer while sync has
    /// stalled.
    struct Stalled;

    #[async_trait::async_trait]
    impl crate::Backend for Stalled {
        fn kind(&self) -> &'static str {
            "stalled"
        }
        async fn put(&self, _: &str, _: Vec<u8>, _: crate::Condition) -> Result<crate::ObjectMeta> {
            std::future::pending().await
        }
        async fn get(&self, _: &str, _: Option<&str>) -> Result<(Vec<u8>, crate::ObjectMeta)> {
            std::future::pending().await
        }
        async fn head(&self, _: &str) -> Result<Option<crate::ObjectMeta>> {
            std::future::pending().await
        }
        async fn list(&self, _: &str) -> Result<Vec<crate::ObjectMeta>> {
            std::future::pending().await
        }
        async fn delete(&self, _: &str, _: crate::Condition) -> Result<()> {
            std::future::pending().await
        }
        async fn versions(&self, _: &str) -> Result<Vec<crate::VersionInfo>> {
            std::future::pending().await
        }
    }

    /// CUA-4002: with sync stalled, every request still gets an answer
    /// within [`OP_DEADLINE`] (an I/O error), below the guest client's
    /// 5 s `timeo`. Before, a `mkdir` waited as long as the store did, the
    /// kernel kept the folder busy, an agent start's `mkdir -p` was killed
    /// at 30 s ("guest command failed (None)") and the mount was declared
    /// dead.
    #[tokio::test(start_paused = true)]
    async fn a_stalled_store_fails_each_request_in_time_instead_of_hanging_the_mount() {
        let dir = tempfile::tempdir().unwrap();
        let drive = Drive::new(Arc::new(Stalled), dir.path().join("state"));
        let fs = NfsFs {
            vfs: Vfs::new(&drive, Context::user(), None, None, &dir.path().join("m")).unwrap(),
            uid: 0,
            gid: 0,
            shared: true,
            key: HandleKey::new(),
            mount_key: random_key().into(),
            boot: next_generation(),
        };
        // The root answers without the store: the client sees a live server.
        assert!(fs.getattr(ROOT).await.is_ok());
        let io = nfsstat3::NFS3ERR_IO as u32;
        let t0 = tokio::time::Instant::now();
        let mkdir = fs.mkdir(ROOT, &b"agents".to_vec().into()).await;
        assert_eq!(mkdir.map(|_| ()).map_err(|e| e as u32), Err(io));
        let listing = fs.readdir(ROOT, 0, 100).await;
        assert_eq!(listing.map(|_| ()).map_err(|e| e as u32), Err(io));
        let lookup = fs.lookup(ROOT, &b"public".to_vec().into()).await;
        assert_eq!(lookup.map_err(|e| e as u32), Err(io));
        // Three requests, each answered at its deadline, not at the store's.
        let took = t0.elapsed();
        assert!(
            took >= OP_DEADLINE * 3 && took < OP_DEADLINE * 3 + Duration::from_secs(1),
            "{took:?}"
        );
        assert!(
            OP_DEADLINE < Duration::from_secs(5),
            "below the guest's timeo"
        );
    }

    /// A CREATE that names no size opens the file that is there: only one
    /// that asks for size 0 empties it.
    #[tokio::test]
    async fn a_create_without_a_size_keeps_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let user = fs(dir.path(), Context::user(), "u");
        let public = user.vfs.lookup(ROOT, "public").await.unwrap().ino;
        let f = user.vfs.create(public, "a.txt").await.unwrap();
        user.vfs.write(f.ino, 0, b"kept").await.unwrap();
        let name = filename3::from(&b"a.txt"[..]);
        let made = async |size| {
            let attr = sattr3 {
                size,
                ..Default::default()
            };
            let r = user.create(public, &name, attr).await;
            r.map_err(|e| e as u32).unwrap().1.size
        };
        assert_eq!(made(set_size3::Void).await, 4);
        assert_eq!(user.vfs.read(f.ino, 0, 10).await.unwrap().0, b"kept");
        assert_eq!(made(set_size3::size(0)).await, 0);
    }

    /// A store whose listings fail while `down` is set; everything else
    /// answers.
    #[derive(Default)]
    struct Unlisted {
        store: crate::shelf::Shelf,
        down: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl crate::Backend for Unlisted {
        fn kind(&self) -> &'static str {
            "unlisted"
        }
        async fn put(&self, k: &str, b: Vec<u8>, c: crate::Condition) -> Result<crate::ObjectMeta> {
            self.store.put(k, b, c).await
        }
        async fn get(&self, k: &str, v: Option<&str>) -> Result<(Vec<u8>, crate::ObjectMeta)> {
            self.store.get(k, v).await
        }
        async fn head(&self, k: &str) -> Result<Option<crate::ObjectMeta>> {
            self.store.head(k).await
        }
        async fn list(&self, p: &str) -> Result<Vec<crate::ObjectMeta>> {
            if self.down.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(Error::Backend("503 slow down".into()));
            }
            self.store.list(p).await
        }
        async fn delete(&self, k: &str, c: crate::Condition) -> Result<()> {
            self.store.delete(k, c).await
        }
        async fn versions(&self, k: &str) -> Result<Vec<crate::VersionInfo>> {
            self.store.versions(k).await
        }
    }

    /// A store that cannot say whether a file is there has not said that it
    /// is not: neither kind of CREATE empties the file then.
    #[tokio::test]
    async fn a_create_while_the_store_cannot_list_keeps_the_file() {
        use crate::Backend as _;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Unlisted::default());
        let key = "public/a.txt";
        let put = store.put(key, b"kept".to_vec(), crate::Condition::None);
        put.await.unwrap();
        let drive = Drive::new(store.clone(), dir.path().join("state"));
        let mut user = fs(dir.path(), Context::user(), "u");
        user.vfs = Vfs::new(&drive, Context::user(), None, None, &dir.path().join("m")).unwrap();
        // A folder nobody has listed yet.
        let public = user.vfs.lookup(ROOT, "public").await.unwrap().ino;
        store.down.store(true, std::sync::atomic::Ordering::SeqCst);
        let name = filename3::from(&b"a.txt"[..]);
        let opened = user.create(public, &name, sattr3::default()).await;
        let made = user.create_exclusive(public, &name).await;
        user.vfs.flush_all().await.unwrap();
        assert_eq!(store.get(key, None).await.unwrap().0, b"kept");
        let io = Err(nfsstat3::NFS3ERR_IO as u32);
        assert_eq!(opened.map(|_| ()).map_err(|e| e as u32), io);
        assert_eq!(made.map(|_| ()).map_err(|e| e as u32), io);
    }

    /// `rm -r` and `find -delete` remove what they have read before they
    /// read on: the next page has every file that is left.
    #[tokio::test]
    async fn a_listing_goes_on_after_the_files_it_gave_are_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let user = fs(dir.path(), Context::user(), "u");
        let public = user.vfs.lookup(ROOT, "public").await.unwrap().ino;
        for i in 0..9 {
            user.vfs.create(public, &format!("f{i}")).await.unwrap();
        }
        let (mut last, mut removed) = (0, 0);
        loop {
            let page = user.readdir(public, last, 3).await;
            let page = page.map_err(|e| e as u32).unwrap();
            for e in &page.entries {
                last = e.fileid;
                let gone = user.remove(public, &e.name).await;
                gone.map_err(|e| e as u32).unwrap();
                removed += 1;
            }
            if page.end {
                break;
            }
        }
        assert_eq!(removed, 9);
        assert!(user.vfs.readdir(public).await.unwrap().is_empty());
    }

    /// The client's count is a request, not a size this process has to hold
    /// in memory: a guest could ask for 4 GiB at a time.
    #[tokio::test]
    async fn a_read_is_bounded_whatever_the_client_asks_for() {
        let dir = tempfile::tempdir().unwrap();
        let user = fs(dir.path(), Context::user(), "u");
        let public = user.vfs.lookup(ROOT, "public").await.unwrap().ino;
        let f = user.vfs.create(public, "big").await.unwrap().ino;
        let size = 2 * u64::from(IO_SIZE) + 1;
        user.vfs.truncate(f, size).await.unwrap();
        let (mut at, mut ended) = (0, false);
        while !ended {
            let read = user.read(f, at, u32::MAX).await;
            let (bytes, eof) = read.map_err(|e| e as u32).unwrap();
            assert!(bytes.len() <= IO_SIZE as usize, "{}", bytes.len());
            at += bytes.len() as u64;
            ended = eof;
        }
        assert_eq!(at, size);
    }
}
