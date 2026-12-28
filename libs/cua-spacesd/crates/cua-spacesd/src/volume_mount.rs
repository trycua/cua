// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The Linux guest mount of Cua Volume: FUSE over the file operations
//! protocol, dialled through the driver's loopback volume listener (whose
//! connections the driver relays to the client over `/volume`).
//!
//! The mount needs root: gVisor refuses an unprivileged `fusermount3`, and
//! does not honour setuid binaries, so `sudo` cannot elevate there either.
//! Two entry points:
//!
//! - `cua-spacesd volume-helper`: a root service started by the image's init
//!   (supervisord in containers, systemd in VMs). It listens on
//!   [`HELPER_SOCKET`], accepts requests only from the allowed user, and
//!   mounts on a directory that user owns (fusermount's rule).
//! - `cua-spacesd volume-mount`: one mount in the foreground, for a driver
//!   that is root or can `sudo -n`.
//!
//! - `cua-spacesd volume-bind`: one bind mount of a folder of the volume at
//!   another path (a named volume mounted into the Space), or the undoing
//!   of one. The helper answers the same as `bind`/`unbind` requests.
//!   Binds are recorded in [`BIND_REGISTRY`] so a restarted driver can
//!   undo what the one before it left. The helper and `volume-bind` are
//!   separate processes, so each bind or unbind holds the registry's lock
//!   from its first look at the registry to its last write.
//!
//! The caller of the helper may own folders on the way to a mount point and
//! change them at any time, so no path is checked and then used: it is
//! opened once, following no symbolic link, and the checks and the mount are
//! made on what was opened (see [`cua_volume::mountpoint`]).
//!
//! A mount ends on request, on SIGTERM, or when the client goes away.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use clap::Args;
use cua_volume::mountpoint::{self, MountPoint, Walk};
use cua_volume::remote::RemoteFs;
use cua_volume::vfs::{FsOps, ROOT};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{oneshot, Mutex};

/// Where the helper listens.
pub const HELPER_SOCKET: &str = "/run/cua/volume.sock";

/// Where the binds in place are recorded (one target per line).
pub const BIND_REGISTRY: &str = "/run/cua/volume-binds";

/// How long the helper waits for a mount to become ready.
const MOUNT_TIMEOUT: Duration = Duration::from_secs(20);

/// Maximum length of one JSON request line accepted on the helper socket.
const MAX_REQUEST_LINE: usize = 64 * 1024;

/// How long a caller of the helper may take to send its request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Arguments of `volume-bind`.
#[derive(Args, Debug)]
pub struct VolumeBindArgs {
    /// The folder to bind (inside the mounted volume).
    #[arg(long)]
    source: Option<PathBuf>,
    /// Where it appears.
    #[arg(long)]
    target: Option<PathBuf>,
    /// Make the bind read-only.
    #[arg(long)]
    read_only: bool,
    /// Undo the bind at `--target`.
    #[arg(long)]
    unbind: bool,
    /// Undo every bind recorded (what a driver that died left).
    #[arg(long)]
    clear: bool,
}

/// Arguments of `volume-mount`.
#[derive(Args, Debug)]
pub struct VolumeMountArgs {
    /// The driver's loopback volume listener.
    #[arg(long)]
    port: u16,
    /// The mount point.
    #[arg(long)]
    path: PathBuf,
    /// The user the files are reported as owned by (default: the user
    /// `sudo` ran this for, else this process).
    #[arg(long)]
    uid: Option<u32>,
    #[arg(long)]
    gid: Option<u32>,
}

/// Arguments of `volume-helper`.
#[derive(Args, Debug)]
pub struct VolumeHelperArgs {
    /// The socket to listen on.
    #[arg(long, default_value = HELPER_SOCKET)]
    socket: PathBuf,
    /// The only uid allowed to ask (the desktop user). Default: any
    /// non-root caller, still limited to mount points it owns.
    #[arg(long)]
    allow_uid: Option<u32>,
}

/// One request to the helper (one JSON line; one JSON line answers).
#[derive(Debug, Serialize, Deserialize)]
pub struct HelperRequest {
    /// `mount`, `unmount`, `bind`, `unbind` or `unbind_all`.
    pub op: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub path: PathBuf,
    /// For `bind`: the folder of a mounted volume to bind at `path`.
    #[serde(default)]
    pub source: PathBuf,
    /// For `bind`: read-only.
    #[serde(default)]
    pub read_only: bool,
}

/// The helper's answer.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct HelperReply {
    pub ok: bool,
    #[serde(default)]
    pub error: String,
}

/// Runs `work` where it may block: on a folder that this process serves
/// itself, it waits for the runtime.
async fn off_runtime<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| e.to_string())?
}

/// Mounts on `at` over the listener at `port`, reports on `ready` once
/// mounted (or with the reason it could not), serves until `stop` resolves
/// or the client goes away, then unmounts.
async fn serve_mount(
    port: u16,
    at: Arc<MountPoint>,
    owner: Option<(u32, u32)>,
    ready: oneshot::Sender<Result<(), String>>,
    stop: impl std::future::Future<Output = ()>,
    mounting: Arc<AtomicBool>,
) -> Result<(), String> {
    tokio::pin!(stop);
    let connect = async {
        let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .map_err(|e| format!("the volume listener: {e}"))?;
        let _ = stream.set_nodelay(true);
        let remote = RemoteFs::new(stream);
        // The client answers before anything is mounted.
        remote
            .getattr(ROOT)
            .await
            .map_err(|e| format!("the client did not answer: {e}"))?;
        Ok::<_, String>(remote)
    };
    let remote = tokio::select! {
        biased;
        _ = &mut stop => {
            let _ = ready.send(Err("mount cancelled".into()));
            return Ok(());
        }
        res = connect => {
            match res {
                Ok(remote) => remote,
                Err(e) => {
                    let _ = ready.send(Err(e.clone()));
                    return Err(e);
                }
            }
        }
    };
    // Mark that `mount_at` is about to run before checking `ready`: callers
    // drop `ready_rx` before inspecting `mounting`, so either they wait for a
    // bounded unmount or we observe the closed channel and skip `mount_at`.
    mounting.store(true, Ordering::SeqCst);
    if ready.is_closed() {
        return Err("mount cancelled".into());
    }
    // Small writes are gathered: each one would be a round trip to the host.
    let files = cua_volume::remote::WriteBack::new(remote.clone());
    let mount = match cua_volume::fuse::FuseMount::mount_at(files, at, "cua-volume", owner) {
        Ok(mount) => mount,
        Err(e) => {
            let e = e.to_string();
            let _ = ready.send(Err(e.clone()));
            return Err(e);
        }
    };
    if ready.send(Ok(())).is_err() {
        return mount.unmount().await.map_err(|e| e.to_string());
    }
    loop {
        tokio::select! {
            _ = &mut stop => break,
            _ = tokio::time::sleep(Duration::from_millis(500)) => {
                if remote.is_closed() {
                    break;
                }
            }
        }
    }
    mount.unmount().await.map_err(|e| e.to_string())
}

/// `volume-mount`: one mount in the foreground; returns the exit code.
pub async fn run(args: VolumeMountArgs) -> i32 {
    let (tx, rx) = oneshot::channel();
    let stop = async {
        let mut term =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(s) => s,
                Err(_) => return std::future::pending().await,
            };
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    };
    let from_sudo = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u32>().ok());
    let owner = match (
        args.uid.or_else(|| from_sudo("SUDO_UID")),
        args.gid.or_else(|| from_sudo("SUDO_GID")),
    ) {
        (Some(u), Some(g)) => Some((u, g)),
        _ => None,
    };
    let path = args.path;
    let at = match off_runtime(move || mountpoint::walk(&path)?.create(owner)).await {
        Ok(at) => Arc::new(at),
        Err(e) => {
            eprintln!("volume-mount: {e}");
            return 1;
        }
    };
    let mounting = Arc::new(AtomicBool::new(false));
    let serve = serve_mount(args.port, at, owner, tx, stop, mounting);
    tokio::spawn(async move {
        if let Ok(Err(e)) = rx.await {
            eprintln!("volume-mount: {e}");
        }
    });
    match serve.await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("volume-mount: {e}");
            1
        }
    }
}

/// Directories the helper puts no volume over, however they are owned: a
/// mount over them would let a user replace system files.
const PROTECTED: &[&str] = &[
    "/etc",
    "/bin",
    "/sbin",
    "/lib",
    "/lib32",
    "/lib64",
    "/usr",
    "/proc",
    "/sys",
    "/dev",
    "/run",
    "/boot",
    "/root",
    "/var/lib",
    "/var/run",
    "/var/log",
    "/var/spool",
    "/snap",
];

/// Where any caller may bind without owning the place: the usual spots for
/// mounted data.
const OPEN_ROOTS: &[&str] = &["/mnt", "/media", "/srv", "/data", "/workspace", "/volumes"];

/// Refuses paths under a system directory, and those that are not plain
/// absolute paths.
fn not_a_system_path(target: &Path) -> Result<(), String> {
    mountpoint::components(target)?;
    match PROTECTED.iter().find(|p| target.starts_with(p)) {
        Some(p) => Err(format!("{}: {p} is a system directory", target.display())),
        None => Ok(()),
    }
}

/// Whether `uid` may bind a volume folder at `target`: under one of the
/// usual data roots, or in a place it owns (`nearest`, the deepest folder on
/// the way that exists, and its owner).
fn may_bind(uid: u32, target: &Path, nearest: &Path, nearest_uid: u32) -> Result<(), String> {
    if uid == 0 || nearest_uid == uid || OPEN_ROOTS.iter().any(|r| target.starts_with(r)) {
        return Ok(());
    }
    Err(format!(
        "{} is owned by uid {nearest_uid}, not the caller ({uid}); bind under /mnt or a directory you own",
        nearest.display()
    ))
}

/// Opens `path` for the helper to mount on: a directory that exists and that
/// `uid` owns, as fusermount requires.
fn open_mount_point(uid: u32, path: &Path) -> Result<MountPoint, String> {
    not_a_system_path(path)?;
    owned_mount_point(uid, path)
}

fn owned_mount_point(uid: u32, path: &Path) -> Result<MountPoint, String> {
    let walk = mountpoint::walk(path)?;
    if !walk.exists() {
        return Err(format!(
            "{} does not exist (create it first)",
            path.display()
        ));
    }
    let owner = walk.nearest_uid()?;
    if uid != 0 && owner != uid {
        return Err(format!(
            "{} is owned by uid {owner}, not the caller ({uid})",
            path.display()
        ));
    }
    walk.create(None)
}

/// The list of binds in place, one path per line.
mod bind_registry {
    use std::ffi::OsStr;
    use std::fs::{File, OpenOptions};
    use std::io::{self, ErrorKind, Write as _};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, MutexGuard, PoisonError};

    /// Orders the threads of this process; the file lock orders processes.
    static IN_PROCESS: Mutex<()> = Mutex::new(());

    /// A registry that nobody else reads or changes until this is dropped.
    pub struct Locked {
        path: PathBuf,
        // Released in this order.
        _file: File,
        _in_process: MutexGuard<'static, ()>,
    }

    /// Locks the registry at `path`, waiting for whoever holds it. Blocking:
    /// the holder may be waiting for the runtime (see `off_runtime`).
    pub fn lock(path: &Path) -> Result<Locked, String> {
        let in_process = IN_PROCESS.lock().unwrap_or_else(PoisonError::into_inner);
        let file = lock_file(&path.with_extension("lock"))
            .map_err(|e| format!("lock {}: {e}", path.display()))?;
        Ok(Locked {
            path: path.to_path_buf(),
            _file: file,
            _in_process: in_process,
        })
    }

    /// The registry itself is replaced on every write, so the lock is on a
    /// file next to it that stays. The kernel drops the lock with its holder.
    fn lock_file(path: &Path) -> io::Result<File> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            // Only its owner can open it, and so hold it.
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        loop {
            match file.lock() {
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                locked => return locked.map(|()| file),
            }
        }
    }

    impl Locked {
        /// The recorded binds. A registry that cannot be read is an error,
        /// not an empty one: writing it back would lose what it holds.
        pub fn read(&self) -> Result<Vec<PathBuf>, String> {
            match std::fs::read(&self.path) {
                Ok(text) => Ok(text
                    .split(|b| *b == b'\n')
                    .filter(|line| !line.is_empty())
                    .map(|line| PathBuf::from(OsStr::from_bytes(line)))
                    .collect()),
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
                Err(e) => Err(format!("read {}: {e}", self.path.display())),
            }
        }

        pub fn contains(&self, target: &Path) -> Result<bool, String> {
            Ok(self.read()?.iter().any(|p| p == target))
        }

        /// Adds `target`, once.
        pub fn record(&mut self, target: &Path) -> Result<(), String> {
            let mut all = self.read()?;
            if all.iter().any(|p| p == target) {
                return Ok(());
            }
            all.push(target.to_path_buf());
            self.write(&all)
        }

        /// Removes `target`; fine when it is not there.
        pub fn forget(&mut self, target: &Path) -> Result<(), String> {
            let mut all = self.read()?;
            let before = all.len();
            all.retain(|p| p != target);
            if all.len() == before {
                return Ok(());
            }
            self.write(&all)
        }

        /// Replaces the registry in one step: a crash leaves the old list or
        /// the new one.
        fn write(&mut self, targets: &[PathBuf]) -> Result<(), String> {
            let mut body = Vec::new();
            for target in targets {
                body.extend_from_slice(target.as_os_str().as_bytes());
                body.push(b'\n');
            }
            // One name is enough: only the holder of the lock writes it.
            let tmp = self.path.with_extension("tmp");
            let written = replace(&self.path, &tmp, &body);
            if written.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            written.map_err(|e| format!("write {}: {e}", self.path.display()))
        }
    }

    fn replace(path: &Path, tmp: &Path, body: &[u8]) -> io::Result<()> {
        // Left by a process that died while writing.
        match std::fs::remove_file(tmp) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(tmp)?;
        file.write_all(body)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(tmp, path)?;
        match path.parent() {
            Some(dir) => File::open(dir)?.sync_all(),
            None => Ok(()),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const WRITERS: usize = 8;
        const EACH: usize = 8;

        /// Records `EACH` binds of its own, and undoes one more for each.
        fn churn(registry: &Path, writer: &str) {
            for i in 0..EACH {
                let kept = PathBuf::from(format!("/mnt/{writer}/{i}"));
                let undone = PathBuf::from(format!("/mnt/{writer}/{i}-undone"));
                lock(registry).unwrap().record(&undone).unwrap();
                lock(registry).unwrap().record(&kept).unwrap();
                lock(registry).unwrap().forget(&undone).unwrap();
            }
        }

        fn assert_all_kept(registry: &Path) {
            let mut found = lock(registry).unwrap().read().unwrap();
            found.sort();
            let mut expected: Vec<PathBuf> = (0..WRITERS)
                .flat_map(|w| (0..EACH).map(move |i| format!("/mnt/{w}/{i}").into()))
                .collect();
            expected.sort();
            assert_eq!(found, expected);
        }

        #[test]
        fn concurrent_threads_lose_no_bind() {
            let dir = tempfile::tempdir().unwrap();
            let registry = dir.path().join("run/volume-binds");
            std::thread::scope(|scope| {
                for writer in 0..WRITERS {
                    let registry = &registry;
                    scope.spawn(move || churn(registry, &writer.to_string()));
                }
            });
            assert_all_kept(&registry);
        }

        const CHILD_REGISTRY: &str = "CUA_TEST_BIND_REGISTRY";
        const CHILD_WRITER: &str = "CUA_TEST_BIND_WRITER";

        /// Runs this test again in several processes, which share only the
        /// file lock.
        #[test]
        fn concurrent_processes_lose_no_bind() {
            if let Some(registry) = std::env::var_os(CHILD_REGISTRY) {
                churn(Path::new(&registry), &std::env::var(CHILD_WRITER).unwrap());
                return;
            }
            let dir = tempfile::tempdir().unwrap();
            let registry = dir.path().join("volume-binds");
            let name = std::thread::current().name().unwrap().to_string();
            let children: Vec<_> = (0..WRITERS)
                .map(|writer| {
                    std::process::Command::new(std::env::current_exe().unwrap())
                        .args(["--exact", &name])
                        .env(CHILD_REGISTRY, &registry)
                        .env(CHILD_WRITER, writer.to_string())
                        .stdout(std::process::Stdio::null())
                        .spawn()
                        .unwrap()
                })
                .collect();
            for mut child in children {
                assert!(child.wait().unwrap().success());
            }
            assert_all_kept(&registry);
        }

        #[test]
        fn the_lock_is_held_until_dropped() {
            let dir = tempfile::tempdir().unwrap();
            let registry = dir.path().join("volume-binds");
            let held = lock(&registry).unwrap();
            let other = File::open(registry.with_extension("lock")).unwrap();
            assert!(other.try_lock().is_err());
            drop(held);
            other.try_lock().unwrap();
        }

        #[test]
        fn a_bind_is_recorded_once_and_forgotten() {
            let dir = tempfile::tempdir().unwrap();
            let registry = dir.path().join("volume-binds");
            // Left by a process that died while writing.
            std::fs::write(registry.with_extension("tmp"), b"/torn").unwrap();
            let mut locked = lock(&registry).unwrap();
            let (a, b) = (Path::new("/mnt/a b"), Path::new("/mnt/b"));
            assert!(!locked.contains(a).unwrap());
            for target in [a, b, a] {
                locked.record(target).unwrap();
            }
            assert_eq!(locked.read().unwrap(), [a, b]);
            assert_eq!(std::fs::read(&registry).unwrap(), b"/mnt/a b\n/mnt/b\n");
            assert!(!registry.with_extension("tmp").exists());
            locked.forget(a).unwrap();
            locked.forget(a).unwrap();
            assert!(!locked.contains(a).unwrap());
            assert_eq!(locked.read().unwrap(), [b]);
        }

        #[test]
        fn an_unreadable_registry_is_not_taken_for_an_empty_one() {
            let dir = tempfile::tempdir().unwrap();
            let registry = dir.path().join("volume-binds");
            std::fs::create_dir(&registry).unwrap();
            let mut locked = lock(&registry).unwrap();
            assert!(locked.read().is_err());
            assert!(locked.record(Path::new("/mnt/a")).is_err());
            assert!(registry.is_dir());
        }
    }
}

fn lock_registry() -> Result<bind_registry::Locked, String> {
    bind_registry::lock(Path::new(BIND_REGISTRY))
}

/// Binds the open folder `source` at `target` (read-only when asked) and
/// records the bind. `target` is opened, `allow` decides on what was opened,
/// and folders that are missing are created (owned by `owner` when given).
/// Needs root.
fn bind(
    source: &OwnedFd,
    target: &Path,
    read_only: bool,
    owner: Option<(u32, u32)>,
    allow: impl FnOnce(&Walk) -> Result<(), String>,
) -> Result<(), String> {
    // A second bind at the same place replaces the first.
    let mut registry = lock_registry()?;
    if registry.contains(target)? {
        unbind_locked(&mut registry, target)?;
    }
    let walk = mountpoint::walk(target)?;
    allow(&walk)?;
    let at = walk.create(owner)?;
    mountpoint::bind(source, &at, read_only)
        .map_err(|e| format!("bind at {}: {e}", target.display()))?;
    // A bind that is not recorded would never be undone.
    registry.record(target).inspect_err(|_| {
        let _ = mountpoint::unmount(target);
    })
}

/// Undoes the bind at `target` (lazily, so a busy folder lets go at once);
/// fine when there is none.
fn unbind(target: &Path) -> Result<(), String> {
    unbind_locked(&mut lock_registry()?, target)
}

/// [`unbind`], only when the bind is one that was recorded.
fn unbind_recorded(target: &Path) -> Result<(), String> {
    let mut registry = lock_registry()?;
    if registry.contains(target)? {
        unbind_locked(&mut registry, target)?;
    }
    Ok(())
}

fn unbind_locked(registry: &mut bind_registry::Locked, target: &Path) -> Result<(), String> {
    let undone = mountpoint::unmount(target).map_err(|e| format!("unbind {e}"));
    let forgotten = registry.forget(target);
    undone.and(forgotten)
}

/// Undoes every recorded bind.
fn unbind_all() -> Result<(), String> {
    let mut registry = lock_registry()?;
    for target in registry.read()? {
        if let Err(e) = unbind_locked(&mut registry, &target) {
            eprintln!("volume binds: {e}");
        }
    }
    Ok(())
}

/// [`unbind_all`] on the way to an unmount, which goes ahead regardless.
async fn release_binds() {
    if let Err(e) = off_runtime(unbind_all).await {
        eprintln!("volume binds: {e}");
    }
}

/// Opens the folder `volume-bind` was asked to bind.
fn open_source(source: &Path) -> Result<OwnedFd, String> {
    let walk = mountpoint::walk(source)?;
    if !walk.exists() {
        return Err(format!("{}: not a folder in the volume", source.display()));
    }
    walk.create(None)?.open_below(Path::new(""))
}

/// `volume-bind`: one bind (or its undoing); returns the exit code.
pub fn run_bind(args: VolumeBindArgs) -> i32 {
    // SAFETY: geteuid never fails.
    let root = unsafe { libc::geteuid() } == 0;
    let from_sudo = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u32>().ok());
    let owner = match (from_sudo("SUDO_UID"), from_sudo("SUDO_GID")) {
        (Some(u), Some(g)) => Some((u, g)),
        _ => None,
    };
    let result = if args.clear {
        unbind_all()
    } else {
        match (&args.target, &args.source) {
            (Some(t), _) if args.unbind => unbind(t),
            (Some(t), Some(s)) if root => open_source(s)
                .and_then(|source| bind(&source, t, args.read_only, owner, |_| Ok(()))),
            (Some(_), Some(_)) => Err("volume-bind must run as root".to_string()),
            _ => Err("--target (and --source) are required".to_string()),
        }
    };
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("volume-bind: {e}");
            1
        }
    }
}

static NEXT_MOUNT_ID: AtomicU64 = AtomicU64::new(1);

/// A mount the helper serves.
struct Mounted {
    at: Arc<MountPoint>,
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

/// Lifecycle state of a mount slot tracked by the helper.
///
/// A slot starts as [`MountSlot::Starting`] so duplicate concurrent `mount`
/// requests for the same path are blocked while `bind` only matches slots that
/// have reached [`MountSlot::Ready`].
enum MountSlot {
    Starting {
        id: u64,
        mounting: Arc<AtomicBool>,
        stop: oneshot::Sender<()>,
        task: tokio::task::JoinHandle<()>,
    },
    Ready {
        id: u64,
        mounted: Mounted,
    },
}

impl MountSlot {
    fn id(&self) -> u64 {
        match self {
            Self::Starting { id, .. } | Self::Ready { id, .. } => *id,
        }
    }

    fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }

    fn into_control(self) -> (oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
        match self {
            Self::Starting { stop, task, .. }
            | Self::Ready {
                mounted: Mounted { stop, task, .. },
                ..
            } => (stop, task),
        }
    }
}

type Mounts = Arc<Mutex<HashMap<PathBuf, MountSlot>>>;

async fn take_mount_if_id(mounts: &Mounts, path: &Path, id: u64) -> Option<MountSlot> {
    let mut guard = mounts.lock().await;
    if guard.get(path).is_some_and(|slot| slot.id() == id) {
        guard.remove(path)
    } else {
        None
    }
}

async fn stop_slot(slot: MountSlot, wait: Duration) {
    let (stop, mut task) = slot.into_control();
    let _ = stop.send(());
    if wait.is_zero() || tokio::time::timeout(wait, &mut task).await.is_err() {
        task.abort();
    }
}

async fn abort_starting(mounts: &Mounts, path: &Path, id: u64) {
    let Some(slot) = take_mount_if_id(mounts, path, id).await else {
        return;
    };
    let in_mount = matches!(
        &slot,
        MountSlot::Starting { mounting, .. } if mounting.load(Ordering::SeqCst)
    );
    let wait = if in_mount {
        Duration::from_secs(5)
    } else {
        Duration::ZERO
    };
    stop_slot(slot, wait).await;
}

async fn await_mount_ready(
    mounts: &Mounts,
    path: &Path,
    id: u64,
    at: Arc<MountPoint>,
    ready_rx: oneshot::Receiver<Result<(), String>>,
    timeout: Duration,
) -> Result<(), String> {
    let outcome = tokio::time::timeout(timeout, ready_rx).await;
    match outcome {
        Ok(Ok(Ok(()))) => {
            let mut guard = mounts.lock().await;
            if !guard.get(path).is_some_and(|slot| slot.id() == id) {
                return Err("the mount stopped while starting".into());
            }
            match guard.remove(path) {
                Some(MountSlot::Starting { id, stop, task, .. }) => {
                    guard.insert(
                        path.to_path_buf(),
                        MountSlot::Ready {
                            id,
                            mounted: Mounted { at, stop, task },
                        },
                    );
                    Ok(())
                }
                Some(slot @ MountSlot::Ready { .. }) => {
                    guard.insert(path.to_path_buf(), slot);
                    Ok(())
                }
                None => Err("the mount stopped while starting".into()),
            }
        }
        Ok(Ok(Err(e))) => {
            abort_starting(mounts, path, id).await;
            Err(e)
        }
        Ok(Err(_)) => {
            abort_starting(mounts, path, id).await;
            Err("the mount task exited before becoming ready".into())
        }
        Err(_) => {
            abort_starting(mounts, path, id).await;
            Err(format!(
                "the mount did not come up in {} s",
                timeout.as_secs()
            ))
        }
    }
}

/// The `bind` request of `uid`: only folders of a volume mounted here, opened
/// from its mount point.
async fn bind_request(
    (uid, gid): (u32, u32),
    req: HelperRequest,
    mounts: &Mounts,
) -> Result<(), String> {
    not_a_system_path(&req.path)?;
    let volume = mounts.lock().await.iter().find_map(|(root, slot)| {
        let MountSlot::Ready { mounted, .. } = slot else {
            return None;
        };
        let below = req.source.strip_prefix(root).ok()?;
        Some((mounted.at.clone(), below.to_path_buf()))
    });
    let Some((volume, below)) = volume else {
        return Err(format!(
            "{}: only folders of a mounted volume can be bound",
            req.source.display()
        ));
    };
    off_runtime(move || {
        let source = volume.open_below(&below)?;
        bind(&source, &req.path, req.read_only, Some((uid, gid)), |w| {
            may_bind(uid, &req.path, w.nearest(), w.nearest_uid()?)
        })
    })
    .await
}

async fn handle(
    stream: tokio::net::UnixStream,
    allow_uid: Option<u32>,
    mounts: Mounts,
) -> std::io::Result<()> {
    let cred = stream.peer_cred()?;
    let (uid, gid) = (cred.uid(), cred.gid());
    let (read, mut write) = stream.into_split();
    let mut line = String::new();
    // Any user may connect, so a silent peer must not hold a descriptor.
    let mut request = BufReader::new(read.take((MAX_REQUEST_LINE + 1) as u64));
    tokio::time::timeout(REQUEST_TIMEOUT, request.read_line(&mut line)).await??;
    let parsed = if line.len() > MAX_REQUEST_LINE {
        Err(format!("request exceeds {MAX_REQUEST_LINE} bytes"))
    } else {
        serde_json::from_str::<HelperRequest>(&line).map_err(|e| format!("bad request: {e}"))
    };
    let reply = match parsed {
        Err(error) => HelperReply { ok: false, error },
        Ok(_) if uid != 0 && allow_uid.is_some_and(|a| a != uid) => HelperReply {
            ok: false,
            error: format!("uid {uid} may not use the volume helper"),
        },
        Ok(req) => match req.op.as_str() {
            "mount" => match off_runtime({
                let path = req.path.clone();
                move || open_mount_point(uid, &path)
            })
            .await
            {
                Err(e) => HelperReply {
                    ok: false,
                    error: e,
                },
                Ok(at) => {
                    let mut m = mounts.lock().await;
                    if m.contains_key(&req.path) {
                        HelperReply {
                            ok: false,
                            error: format!("{} is already mounted", req.path.display()),
                        }
                    } else {
                        let id = NEXT_MOUNT_ID.fetch_add(1, Ordering::Relaxed);
                        let (ready_tx, ready_rx) = oneshot::channel();
                        let (stop_tx, stop_rx) = oneshot::channel::<()>();
                        let mounting = Arc::new(AtomicBool::new(false));
                        let (path, port, ms) = (req.path.clone(), req.port, mounts.clone());
                        let at = Arc::new(at);
                        let volume = at.clone();
                        let task_mounting = mounting.clone();
                        let task = tokio::spawn(async move {
                            let stop = async {
                                let _ = stop_rx.await;
                            };
                            // The files belong to the caller, whose rights
                            // the kernel then checks.
                            let owner = Some((uid, gid));
                            if let Err(e) =
                                serve_mount(port, volume, owner, ready_tx, stop, task_mounting)
                                    .await
                            {
                                eprintln!("volume-helper: {}: {e}", path.display());
                            }
                            // Ended on its own (the client left): forget it.
                            if take_mount_if_id(&ms, &path, id)
                                .await
                                .is_some_and(|slot| slot.is_ready())
                            {
                                release_binds().await;
                            }
                        });
                        m.insert(
                            req.path.clone(),
                            MountSlot::Starting {
                                id,
                                mounting,
                                stop: stop_tx,
                                task,
                            },
                        );
                        drop(m);
                        match await_mount_ready(&mounts, &req.path, id, at, ready_rx, MOUNT_TIMEOUT)
                            .await
                        {
                            Ok(()) => HelperReply {
                                ok: true,
                                ..Default::default()
                            },
                            Err(error) => HelperReply { ok: false, error },
                        }
                    }
                }
            },
            "bind" => match bind_request((uid, gid), req, &mounts).await {
                Ok(()) => HelperReply {
                    ok: true,
                    ..Default::default()
                },
                Err(error) => HelperReply { ok: false, error },
            },
            "unbind" => {
                // Only what a bind of this helper recorded.
                match off_runtime(move || unbind_recorded(&req.path)).await {
                    Ok(()) => HelperReply {
                        ok: true,
                        ..Default::default()
                    },
                    Err(error) => HelperReply { ok: false, error },
                }
            }
            "unbind_all" => match off_runtime(unbind_all).await {
                Ok(()) => HelperReply {
                    ok: true,
                    ..Default::default()
                },
                Err(error) => HelperReply { ok: false, error },
            },
            "unmount" => {
                // The binds of the volume go first: they would hold it busy.
                release_binds().await;
                let entry = mounts.lock().await.remove(&req.path);
                match entry {
                    Some(slot) => {
                        stop_slot(slot, Duration::from_secs(15)).await;
                        HelperReply {
                            ok: true,
                            ..Default::default()
                        }
                    }
                    None => HelperReply {
                        ok: true,
                        ..Default::default()
                    },
                }
            }
            other => HelperReply {
                ok: false,
                error: format!("unknown op {other:?}"),
            },
        },
    };
    let mut out = serde_json::to_vec(&reply).unwrap_or_default();
    out.push(b'\n');
    write.write_all(&out).await
}

/// `volume-helper`: the root mount service; returns the exit code.
pub async fn run_helper(args: VolumeHelperArgs) -> i32 {
    // SAFETY: geteuid never fails.
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("volume-helper: must run as root");
        return 1;
    }
    if let Some(dir) = args.socket.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::remove_file(&args.socket);
    let listener = match tokio::net::UnixListener::bind(&args.socket) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("volume-helper: {}: {e}", args.socket.display());
            return 1;
        }
    };
    {
        use std::os::unix::fs::PermissionsExt as _;
        // Anyone may connect; the peer's uid decides what it may do.
        let _ = std::fs::set_permissions(&args.socket, std::fs::Permissions::from_mode(0o666));
    }
    let mounts: Mounts = Arc::default();
    let mut term = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("volume-helper: signals: {e}");
            return 1;
        }
    };
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let m = mounts.clone();
                        let allow = args.allow_uid;
                        tokio::spawn(async move {
                            if let Err(e) = handle(stream, allow, m).await {
                                eprintln!("volume-helper: {e}");
                            }
                        });
                    }
                    Err(e) => cua_spacesd::accept_failed("volume-helper", &e).await,
                }
            }
            _ = term.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    // Unmount everything on the way out, binds first.
    release_binds().await;
    let all: Vec<_> = mounts.lock().await.drain().collect();
    for (_, slot) in all {
        stop_slot(slot, Duration::from_secs(15)).await;
    }
    let _ = std::fs::remove_file(&args.socket);
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_volume_goes_over_a_system_directory() {
        for bad in [
            "/etc",
            "/etc/",
            "//etc",
            "/etc/sudoers.d",
            "/usr/bin",
            "/proc/1",
            "/",
            "/run/cua",
            "/lib/x",
            "/root/x",
            "relative",
            "",
            "/mnt/../etc",
            "/mnt/./x",
            "/mnt/x\n/etc",
            "/mnt/x\0",
        ] {
            assert!(not_a_system_path(Path::new(bad)).is_err(), "{bad:?}");
            assert!(open_mount_point(0, Path::new(bad)).is_err(), "{bad:?}");
        }
        for good in ["/mnt/shared", "/home/u/Cua Volume", "/volume", "/etcetera"] {
            assert!(not_a_system_path(Path::new(good)).is_ok(), "{good}");
        }
    }

    #[test]
    fn binds_go_under_data_roots_or_in_owned_places() {
        let may = |uid, target: &str, nearest: &str, owner| {
            may_bind(uid, Path::new(target), Path::new(nearest), owner)
        };
        // The usual data roots, whoever owns them.
        assert!(may(1000, "/mnt/shared", "/mnt", 0).is_ok());
        assert!(may(1000, "/data/in", "/data/in", 0).is_ok());
        // A place the caller owns, existing or to be created.
        assert!(may(1000, "/home/u", "/home/u", 1000).is_ok());
        assert!(may(1000, "/home/u/work/shared", "/home/u", 1000).is_ok());
        // Not one it does not own; root may use any.
        assert!(may(1000, "/opt/tools", "/opt", 0)
            .unwrap_err()
            .contains("owned by"));
        assert!(may(1000, "/home/other", "/home", 0).is_err());
        assert!(may(0, "/opt/tools", "/opt", 1000).is_ok());
    }

    #[test]
    fn only_the_owner_may_mount_on_a_directory() {
        use std::os::unix::fs::{symlink, MetadataExt as _};
        let keep = tempfile::tempdir().unwrap();
        let dir = keep.path().canonicalize().unwrap();
        // SAFETY: geteuid never fails.
        let me = unsafe { libc::geteuid() };
        let real = dir.join("real");
        std::fs::create_dir_all(real.join("sub")).unwrap();
        assert_eq!(std::fs::metadata(&real).unwrap().uid(), me);
        assert!(owned_mount_point(me, &real).is_ok());
        assert!(owned_mount_point(me + 1, &real)
            .unwrap_err()
            .contains("owned by"));
        assert!(owned_mount_point(me, Path::new("relative")).is_err());
        assert!(owned_mount_point(me, &real.join("missing"))
            .unwrap_err()
            .contains("create it first"));
        // The caller owns the links, and what the first two lead to.
        symlink(&real, dir.join("link")).unwrap();
        symlink("/etc", dir.join("etc")).unwrap();
        for bad in ["link", "link/sub", "etc", "etc/new"] {
            assert!(
                owned_mount_point(me, &dir.join(bad))
                    .unwrap_err()
                    .contains("not a directory"),
                "{bad}"
            );
        }
        let up = dir.join("real/../real");
        assert!(owned_mount_point(me, &up).is_err());
    }

    /// Sends one request to the helper, as this process.
    async fn ask(mounts: &Mounts, request: serde_json::Value) -> HelperReply {
        let (mut client, server) = tokio::net::UnixStream::pair().unwrap();
        let served = tokio::spawn(handle(server, None, mounts.clone()));
        client
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let mut line = String::new();
        BufReader::new(client).read_line(&mut line).await.unwrap();
        served.await.unwrap().unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn make_starting(id: u64) -> (MountSlot, oneshot::Receiver<()>, oneshot::Receiver<()>) {
        let (stop_tx, stop_rx) = oneshot::channel();
        let (alive_tx, alive_rx) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let _keep = alive_tx;
            std::future::pending::<()>().await;
        });
        let slot = MountSlot::Starting {
            id,
            mounting: Arc::new(AtomicBool::new(false)),
            stop: stop_tx,
            task,
        };
        (slot, stop_rx, alive_rx)
    }

    #[tokio::test]
    async fn bind_is_rejected_and_duplicate_mount_blocked_while_starting() {
        use serde_json::json;
        let keep = tempfile::tempdir().unwrap();
        let dir = keep.path().canonicalize().unwrap();
        let volume = dir.join("volume");
        let sub = volume.join("sub");
        let target = dir.join("target");
        std::fs::create_dir_all(&sub).unwrap();
        let mounts: Mounts = Arc::default();
        let (slot, _stop_rx, _alive_rx) = make_starting(1);
        mounts.lock().await.insert(volume.clone(), slot);

        // SAFETY: geteuid/getegid never fail.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        let req = HelperRequest {
            op: "bind".into(),
            port: 0,
            path: target,
            source: sub,
            read_only: true,
        };
        let err = bind_request((uid, gid), req, &mounts).await.unwrap_err();
        assert!(
            err.contains("only folders of a mounted volume can be bound"),
            "{err}"
        );

        let dup = ask(&mounts, json!({"op": "mount", "port": 1, "path": volume})).await;
        assert!(!dup.ok);
        assert!(dup.error.contains("already mounted"), "{}", dup.error);

        let removed = mounts.lock().await.remove(&volume).unwrap();
        stop_slot(removed, Duration::ZERO).await;
    }

    #[tokio::test]
    async fn mount_timeout_and_failure_clean_up_starting_entry() {
        let keep = tempfile::tempdir().unwrap();
        let dir = keep.path().canonicalize().unwrap();
        let volume = dir.join("volume");
        std::fs::create_dir(&volume).unwrap();
        let at = Arc::new(mountpoint::walk(&volume).unwrap().create(None).unwrap());
        let mounts: Mounts = Arc::default();

        // Timeout: entry is removed, stop is signaled, and the task is aborted.
        let (slot, stop_rx, alive_rx) = make_starting(10);
        mounts.lock().await.insert(volume.clone(), slot);
        let (_ready_tx, ready_rx) = oneshot::channel::<Result<(), String>>();
        let err = await_mount_ready(
            &mounts,
            &volume,
            10,
            at.clone(),
            ready_rx,
            Duration::from_millis(50),
        )
        .await
        .unwrap_err();
        assert!(err.contains("did not come up"), "{err}");
        assert!(!mounts.lock().await.contains_key(&volume));
        assert!(stop_rx.await.is_ok());
        assert!(tokio::time::timeout(Duration::from_secs(1), alive_rx)
            .await
            .unwrap()
            .is_err());

        // Explicit setup error: entry is removed and stop is signaled.
        let (slot, stop_rx, _alive_rx) = make_starting(11);
        mounts.lock().await.insert(volume.clone(), slot);
        let (ready_tx, ready_rx) = oneshot::channel::<Result<(), String>>();
        ready_tx.send(Err("boom".into())).unwrap();
        let err = await_mount_ready(
            &mounts,
            &volume,
            11,
            at.clone(),
            ready_rx,
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert_eq!(err, "boom");
        assert!(!mounts.lock().await.contains_key(&volume));
        assert!(stop_rx.await.is_ok());

        // Dropped ready sender: entry is removed and stop is signaled.
        let (slot, stop_rx, _alive_rx) = make_starting(12);
        mounts.lock().await.insert(volume.clone(), slot);
        let (ready_tx, ready_rx) = oneshot::channel::<Result<(), String>>();
        drop(ready_tx);
        let err = await_mount_ready(
            &mounts,
            &volume,
            12,
            at.clone(),
            ready_rx,
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert!(err.contains("exited before becoming ready"), "{err}");
        assert!(!mounts.lock().await.contains_key(&volume));
        assert!(stop_rx.await.is_ok());

        // Stale timeout for an older id leaves a newer slot untouched.
        let (slot, _stop_rx, _alive_rx) = make_starting(14);
        mounts.lock().await.insert(volume.clone(), slot);
        let (_ready_tx, ready_rx) = oneshot::channel::<Result<(), String>>();
        let _ = await_mount_ready(
            &mounts,
            &volume,
            13,
            at.clone(),
            ready_rx,
            Duration::from_millis(20),
        )
        .await;
        assert_eq!(mounts.lock().await.get(&volume).unwrap().id(), 14);

        // Ready signal promotes the matching slot.
        let (ready_tx, ready_rx) = oneshot::channel::<Result<(), String>>();
        ready_tx.send(Ok(())).unwrap();
        await_mount_ready(&mounts, &volume, 14, at, ready_rx, Duration::from_secs(1))
            .await
            .unwrap();
        assert!(mounts.lock().await.get(&volume).unwrap().is_ready());
        let removed = mounts.lock().await.remove(&volume).unwrap();
        stop_slot(removed, Duration::ZERO).await;
    }

    #[tokio::test]
    async fn a_silent_caller_is_dropped() {
        let (_client, server) = tokio::net::UnixStream::pair().unwrap();
        let served =
            tokio::time::timeout(REQUEST_TIMEOUT * 2, handle(server, None, Arc::default()));
        assert!(served.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn oversized_request_line_is_rejected() {
        let mounts: Mounts = Arc::default();
        let (client, server) = tokio::net::UnixStream::pair().unwrap();
        let served = tokio::spawn(handle(server, None, mounts));
        let (read, mut write) = client.into_split();
        let payload = format!("{}\n", "a".repeat(MAX_REQUEST_LINE + 1));
        let writer = tokio::spawn(async move {
            let _ = write.write_all(payload.as_bytes()).await;
        });
        let mut line = String::new();
        BufReader::new(read).read_line(&mut line).await.unwrap();
        let _ = writer.await;
        served.await.unwrap().unwrap();
        let reply: HelperReply = serde_json::from_str(&line).unwrap();
        assert!(!reply.ok);
        assert!(reply.error.contains("exceeds"), "{}", reply.error);
    }

    /// Opt-in: mounts for real, so it needs root and `/dev/fuse`
    /// (CUA_VOLUME_MOUNT_TEST=1).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_helper_mounts_and_binds_but_not_through_links() {
        use cua_volume::{vfs::Vfs, Condition, Context, Drive};
        use serde_json::json;
        use std::os::unix::fs::symlink;
        if std::env::var("CUA_VOLUME_MOUNT_TEST").as_deref() != Ok("1") {
            eprintln!("skipped: set CUA_VOLUME_MOUNT_TEST=1 and run as root");
            return;
        }
        let keep = tempfile::tempdir().unwrap();
        let dir = keep.path().canonicalize().unwrap();
        let home = dir.join("home");
        let drive = Drive::open_local(&home);
        let user = drive.session(Context::user());
        user.write("public/a.md", b"hello".to_vec(), Condition::None)
            .await
            .unwrap();
        let cache = home.join("drive/m");
        let files = Vfs::new(&drive, Context::user(), None, None, &cache).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(cua_volume::remote::serve(stream, files.clone()));
            }
        });

        let (volume, victim) = (dir.join("volume"), dir.join("victim"));
        std::fs::create_dir(&volume).unwrap();
        std::fs::create_dir_all(victim.join("sub")).unwrap();
        symlink(&victim, dir.join("link")).unwrap();
        let mounts: Mounts = Arc::default();
        for bad in ["link", "link/sub", "volume/../victim"] {
            let request = json!({"op": "mount", "port": port, "path": dir.join(bad)});
            assert!(!ask(&mounts, request).await.ok, "{bad}");
        }
        let request = json!({"op": "mount", "port": port, "path": volume});
        let reply = ask(&mounts, request).await;
        assert!(reply.ok, "{}", reply.error);
        let read = |path: PathBuf| async move { tokio::fs::read_to_string(path).await.ok() };
        let hello = Some("hello".to_string());
        assert_eq!(read(volume.join("public/a.md")).await, hello);

        let bind = |source: &str, target: &str| {
            let (source, path) = (volume.join(source), dir.join(target));
            json!({"op": "bind", "source": source, "path": path, "read_only": true})
        };
        for (source, target) in [
            ("public", "link"),
            ("public", "link/new"),
            ("public/../..", "bound"),
            ("missing", "bound"),
        ] {
            let reply = ask(&mounts, bind(source, target)).await;
            assert!(!reply.ok, "{source} at {target}");
        }
        assert!(!victim.join("new").exists());
        // Twice: the second replaces the first.
        for _ in 0..2 {
            let reply = ask(&mounts, bind("public", "made/bound")).await;
            assert!(reply.ok, "{}", reply.error);
        }
        let bound = dir.join("made/bound");
        assert_eq!(read(bound.join("a.md")).await, hello);
        assert!(tokio::fs::write(bound.join("b.md"), b"x").await.is_err());
        let reply = ask(&mounts, json!({"op": "unbind", "path": bound})).await;
        assert!(reply.ok, "{}", reply.error);
        assert_eq!(read(bound.join("a.md")).await, None);

        // Unmounting takes a bind that is still there with it.
        assert!(ask(&mounts, bind("public", "made/bound")).await.ok);
        let reply = ask(&mounts, json!({"op": "unmount", "path": volume})).await;
        assert!(reply.ok, "{}", reply.error);
        for path in [&volume, &bound] {
            assert!(!cua_volume::fuse::is_mounted(path), "{}", path.display());
        }
    }
}
