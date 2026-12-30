//! The built-in Linux runtime: a small VM cua sets up and boots itself, so
//! Linux Spaces run on a Mac with no Docker, under gVisor, with no setup.
//!
//! # How it works
//!
//! * **Colima, pinned.** A pinned [Colima](https://github.com/abiosoft/colima)
//!   ([`COLIMA_VERSION`]) and [Lima](https://lima-vm.io) ([`LIMA_VERSION`]),
//!   SHA-256 checked, run the VM on Apple's Virtualization.framework (`vz`).
//!   They live in cua's own directory ([`root`]) and run with their own
//!   `HOME` and `COLIMA_HOME` there, in a profile named [`PROFILE`], so a
//!   Colima, Lima or Docker of the user's is never read or touched. Colima
//!   needs a `docker` CLI only to manage Docker contexts; cua gives it a
//!   no-op one, so no Docker context is ever created.
//! * **The disk.** `ghcr.io/trycua/runtime-gvisor` (`libs/images/runtime-gvisor`):
//!   Colima's own Ubuntu Docker disk with gVisor's `runsc` baked in, pinned
//!   by its layer digest ([`DISK_SHA256_ARM64`]), so the first boot
//!   downloads no packages. The profile registers `runsc` as Docker's
//!   default runtime.
//! * **The socket.** Lima forwards the guest's Docker socket to
//!   `<root>/vm/cua/docker.sock` ([`socket`]) over its SSH connection, mode
//!   0600: only this user, and only the SDK knows it is there (it is not a
//!   Docker context and not a well-known socket path).
//!   [`crate::container::ContainerRuntime`] connects to it unchanged:
//!   containers, exec, checkpoints and published ports work as on any
//!   engine. Ports published on the VM's 127.0.0.1 are forwarded to the
//!   Mac's 127.0.0.1 by Lima.
//! * **Host files: job members' and the repo cache.** The VM shares (virtiofs) the
//!   directories cua's job runner keeps a job member's files in
//!   ([`JOB_SHARES`] under the cua home: its work directory, its run's
//!   data, the caches and `uv`), at the same paths, so a job member's
//!   container binds them like on any Linux host. The host's repo cache is
//!   shared too, read-only ([`REPO_CACHE_SHARE`]). Nothing else of the Mac
//!   is in the VM. A VM that booted before it shared them (an older cua)
//!   gets them at its next start: it is restarted at once when no Linux
//!   Space runs, else a job member is refused until it stops by itself.
//! * **Host CA certificates.** CAs this Mac trusts for TLS beyond the public
//!   roots (a TLS-inspecting proxy's) are trusted in the VM too, so image
//!   pulls work behind such a proxy ([`ca`]).
//! * **Lifecycle.** Set up and booted on the first Linux Space that needs
//!   it ([`ensure`]), with the downloads and the boot reported as the
//!   create's progress. One VM for every Linux Space; [`ManagedContainers`]
//!   stops it when no Linux Space runs any more and boots it again on the
//!   next start. [`remove`] (Remove host setup) deletes it and everything
//!   it downloaded.
//! * **Which engine.** [`LinuxSource`] (`cua config set runtime.linux`, the
//!   apps' Settings): `auto` uses a working Docker engine on this Mac and
//!   the built-in runtime otherwise (and keeps using the built-in one once
//!   it exists, so its Spaces stay reachable); `builtin` always the built-in
//!   one; `system` only this Mac's own engine, never downloading anything.

// Provisioning downloads (needs `lume`'s reqwest) and the engine paths need
// `container`; without either, their helpers are intentionally unused.
#![cfg_attr(not(all(feature = "lume", feature = "container")), allow(dead_code))]

use std::path::{Path, PathBuf};

#[path = "managed_setup.rs"]
pub mod setup;

#[path = "managed_wsl.rs"]
pub mod wsl;

#[path = "managed_hyperv.rs"]
pub mod hyperv;

#[path = "managed_ca.rs"]
mod ca;

use crate::error::{Result, VmmError};
use crate::host;

/// Colima's profile (its Lima instance is `colima-cua`).
pub const PROFILE: &str = "cua";
/// Fixed instance name of the runtime VM, as Lima names it.
pub const INSTANCE_NAME: &str = "colima-cua";

/// The directories under the cua home the VM shares: where cua's job
/// runner keeps job members' files (`cua_cluster::jobdir`: attempt and work
/// directories, runs' data, the caches, `uv` for the guest).
pub const JOB_SHARES: [&str; 4] = ["jobs", "job-data", "job-cache", "job-tools"];

/// The host's repo cache under the cua home (`cua_repo_cache::DIR_NAME`),
/// which the VM shares read-only: Spaces clone from it, and only the host
/// writes to it.
pub const REPO_CACHE_SHARE: &str = "repo-cache";

/// A host directory the VM shares, at the same path in the VM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Share {
    /// The directory.
    pub path: PathBuf,
    /// The VM may write to it.
    pub writable: bool,
}

/// Every host directory the VM shares: [`job_shares`], writable, and the
/// repo cache, read-only.
pub fn shares() -> Vec<Share> {
    let mut out: Vec<Share> = job_shares()
        .into_iter()
        .map(|path| Share {
            path,
            writable: true,
        })
        .collect();
    out.push(Share {
        path: host::cua_home().join(REPO_CACHE_SHARE),
        writable: false,
    });
    out
}

/// The job directories the VM shares ([`JOB_SHARES`] under the cua home).
pub fn job_shares() -> Vec<PathBuf> {
    JOB_SHARES
        .iter()
        .map(|n| host::cua_home().join(n))
        .collect()
}

/// Whether the host directory `path` is in the VM, at the same path.
pub fn is_shared(path: &Path) -> bool {
    share_of(path).is_some()
}

/// The share `path` is in.
fn share_of(path: &Path) -> Option<Share> {
    shares().into_iter().find(|s| path.starts_with(&s.path))
}

/// Whether the VM can give `m` to a Space: its host directory is shared, and
/// a read-only share is only mounted read-only.
fn check_shared(m: &crate::Mount) -> Result<()> {
    match share_of(&m.host) {
        None => Err(VmmError::invalid(format!(
            "the built-in Linux runtime shares only cua's job directories and repo cache, not {}",
            m.host.display()
        ))),
        Some(s) if !s.writable && !m.read_only => Err(VmmError::invalid(format!(
            "{} is mounted read-only",
            m.host.display()
        ))),
        Some(_) => Ok(()),
    }
}

/// The pinned Colima release.
pub const COLIMA_VERSION: &str = "0.10.3";
/// The pinned Lima release.
pub const LIMA_VERSION: &str = "2.2.0";
/// The runtime disk's repository and pinned tag.
pub const DISK_REPOSITORY: &str = "trycua/runtime-gvisor";
/// The pinned tag (for people; the digests below are what is checked).
pub const DISK_TAG: &str = "0.1.0-rc2";
/// gVisor release baked into the disk.
pub const GVISOR_VERSION: &str = "20260921.0";

/// The arm64 disk layer's digest (sha256 of the `.raw.gz`) and size.
pub const DISK_SHA256_ARM64: &str =
    "3c59ae07834ec0eba8a4d975ba1e6a988cbc50317d28c18dc4b718f7342a3ae2";
pub const DISK_SIZE_ARM64: u64 = 424_645_618;
/// The amd64 disk layer's digest and size.
pub const DISK_SHA256_AMD64: &str =
    "1505fd0d14e86fc5a211dd18779a4541e95952b32ecef6ef88256d9c3547b254";
pub const DISK_SIZE_AMD64: u64 = 467_981_723;

/// One pinned download.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pin {
    pub url: &'static str,
    pub sha256: &'static str,
    pub size: u64,
}

/// Colima for this Mac's architecture.
pub fn colima_pin() -> Pin {
    if cfg!(target_arch = "x86_64") {
        Pin {
            url: "https://github.com/abiosoft/colima/releases/download/v0.10.3/colima-Darwin-x86_64",
            sha256: "3082737fe8a98afda11cba7d9a20b6e56fe80c6153464beda04bec630758770b",
            size: 16_954_240,
        }
    } else {
        Pin {
            url: "https://github.com/abiosoft/colima/releases/download/v0.10.3/colima-Darwin-arm64",
            sha256: "980ad8bf61a4ca370243f4cb41401a61276dcd2c2502bee7b9b86f9250169f34",
            size: 15_656_320,
        }
    }
}

/// Lima for this Mac's architecture.
pub fn lima_pin() -> Pin {
    if cfg!(target_arch = "x86_64") {
        Pin {
            url: "https://github.com/lima-vm/lima/releases/download/v2.2.0/lima-2.2.0-Darwin-x86_64.tar.gz",
            sha256: "0d6f99c19f6e4bc3c92730c4c29d929e6927f0cb0a0ba1a84383367135a8ff31",
            size: 24_415_554,
        }
    } else {
        Pin {
            url: "https://github.com/lima-vm/lima/releases/download/v2.2.0/lima-2.2.0-Darwin-arm64.tar.gz",
            sha256: "bbdef91774885a0d05f7b048c4eb89ae2bcf3a0c252ae7ca7934e63df76d93c3",
            size: 37_586_365,
        }
    }
}

/// The runtime disk's layer for this Mac's architecture: its digest is
/// checked after the download.
pub fn disk_pin() -> Pin {
    if cfg!(target_arch = "x86_64") {
        Pin {
            url: "",
            sha256: DISK_SHA256_AMD64,
            size: DISK_SIZE_AMD64,
        }
    } else {
        Pin {
            url: "",
            sha256: DISK_SHA256_ARM64,
            size: DISK_SIZE_ARM64,
        }
    }
}

/// Everything the first Linux Space downloads, in bytes.
pub fn first_use_download() -> u64 {
    if cfg!(windows) {
        return wsl::first_use_download();
    }
    colima_pin().size + lima_pin().size + disk_pin().size
}

/// One-line status for `doctor`.
pub const STATUS: &str =
    "built-in Linux runtime (a small VM with Docker and gVisor), set up on first use";

/// [`STATUS`] on Windows.
pub const STATUS_WINDOWS: &str =
    "built-in Linux runtime (a WSL 2 distribution of cua's own with Docker), set up on first use";

/// The setting that picks the Linux engine: `runtime.linux` in
/// `$CUA_HOME/config.toml`, overridden by `CUA_RUNTIME_LINUX`.
pub const SETTING_ENV: &str = "CUA_RUNTIME_LINUX";

/// Which engine local Linux Spaces run on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LinuxSource {
    /// A working Docker engine on this Mac, else the built-in runtime.
    #[default]
    Auto,
    /// Always the built-in runtime.
    Builtin,
    /// Only this Mac's own engine (nothing is downloaded).
    System,
}

impl LinuxSource {
    /// `auto`, `builtin` or `system`.
    pub fn parse(word: &str) -> Option<Self> {
        match word.trim().to_ascii_lowercase().as_str() {
            "auto" | "" => Some(Self::Auto),
            "builtin" | "built-in" => Some(Self::Builtin),
            "system" => Some(Self::System),
            _ => None,
        }
    }

    /// The setting's word.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Builtin => "builtin",
            Self::System => "system",
        }
    }

    /// The setting now: the environment, else the config file, else auto.
    /// Read on every use, so a change in Settings applies at once.
    pub fn current() -> Self {
        Self::of(crate::kinds::source(crate::kinds::RuntimeKind::Container))
    }

    /// `[runtime] container` (or the older `linux`) in `path` (auto when
    /// absent or unreadable).
    pub fn from_config(path: &Path) -> Self {
        Self::of(crate::kinds::source_in(
            crate::kinds::RuntimeKind::Container,
            path,
        ))
    }

    fn of(s: crate::kinds::KindSource) -> Self {
        match s {
            crate::kinds::KindSource::Auto => Self::Auto,
            crate::kinds::KindSource::Builtin => Self::Builtin,
            crate::kinds::KindSource::System => Self::System,
        }
    }

    /// Whether the built-in runtime may be used (and downloaded).
    pub fn allows_builtin(self) -> bool {
        self != Self::System && supported()
    }
}

/// The built-in runtime runs on macOS 13+ (Virtualization.framework) and
/// on Windows (a WSL 2 distribution, [`wsl`]).
pub fn supported() -> bool {
    cfg!(any(target_os = "macos", windows))
}

/// Local Linux Spaces run on the built-in runtime here, as [`choose`]
/// decides without probing an engine: `builtin`, or `auto` once the
/// built-in runtime exists.
pub fn in_use() -> bool {
    supported()
        && match LinuxSource::current() {
            LinuxSource::Builtin => true,
            LinuxSource::Auto => exists(),
            LinuxSource::System => false,
        }
}

/// `$CUA_HOME/runtimes/linux`: everything the built-in runtime has.
pub fn root() -> PathBuf {
    host::cua_home().join("runtimes").join("linux")
}

/// The pinned Colima and Lima.
fn tools_dir() -> PathBuf {
    root().join(format!("colima-{COLIMA_VERSION}-lima-{LIMA_VERSION}"))
}

/// Colima's `COLIMA_HOME` (Lima's home is `<vm>/_lima`).
fn vm_dir() -> PathBuf {
    root().join("vm")
}

/// The `HOME` Colima and Lima run with (their caches, a Docker config
/// nothing reads).
fn home() -> PathBuf {
    root().join("home")
}

/// The Docker API socket of the runtime VM, while it runs.
pub fn socket() -> PathBuf {
    vm_dir().join(PROFILE).join("docker.sock")
}

/// The socket as an engine endpoint.
pub fn endpoint() -> String {
    if cfg!(windows) {
        return wsl::endpoint();
    }
    format!("unix://{}", socket().display())
}

/// Whether an engine endpoint is the built-in runtime's.
pub fn is_endpoint(uri: &str) -> bool {
    if cfg!(windows) {
        return uri == wsl::endpoint();
    }
    Path::new(uri.trim_start_matches("unix://")).starts_with(root())
}

/// Lima's directory for the VM (it exists once the VM was created).
fn instance_dir() -> PathBuf {
    vm_dir().join("_lima").join(INSTANCE_NAME)
}

/// The VM was created (it may be stopped).
pub fn exists() -> bool {
    if cfg!(windows) {
        return windows_runtime().is_some();
    }
    instance_dir().join("lima.yaml").is_file()
}

/// The engine this home's runtime on Windows is on ([`hyperv::Backend::Wsl`] or
/// [`hyperv::Backend::Hyperv`]), whichever version set it up; `None` when there
/// is no runtime.
pub fn windows_runtime() -> Option<hyperv::Backend> {
    runtime_of(
        active_engine(&root()),
        hyperv::Backend::current(),
        hyperv::state(),
        wsl::state(),
    )
}

/// The engine the runtime was last started on (`active`), while it is set up: the
/// `setting` may have changed since, and applies at the next [`ensure`]. Without that
/// record (an older cua set the runtime up), a finished setup counts before a disk
/// nothing is known about, and the setting decides between two finished ones.
fn runtime_of(
    active: Option<hyperv::Backend>,
    setting: hyperv::Backend,
    hyperv: setup::State,
    wsl: setup::State,
) -> Option<hyperv::Backend> {
    use hyperv::Backend;
    use setup::State::{Complete, Unmarked};
    match (active, hyperv, wsl) {
        (Some(Backend::Hyperv), h, _) if h.exists() => Some(Backend::Hyperv),
        (Some(Backend::Wsl), _, w) if w.exists() => Some(Backend::Wsl),
        (_, Complete(_), Complete(_)) if setting == Backend::Wsl => Some(Backend::Wsl),
        (_, Complete(_), _) => Some(Backend::Hyperv),
        (_, _, Complete(_)) => Some(Backend::Wsl),
        (_, Unmarked, _) => Some(Backend::Hyperv),
        (_, _, Unmarked) => Some(Backend::Wsl),
        _ => None,
    }
}

/// Records which engine the runtime at `root` is on. Every process of this home
/// reads it: the one that moves the runtime to the other engine may not be the one
/// that serves its pipe.
fn engine_file(root: &Path) -> PathBuf {
    root.join("engine")
}

/// The engine the runtime at `root` was last started on; `None` when nothing
/// recorded it.
fn active_engine(root: &Path) -> Option<hyperv::Backend> {
    let word = std::fs::read_to_string(engine_file(root)).ok()?;
    hyperv::Backend::parse(&word).filter(|engine| *engine != hyperv::Backend::Auto)
}

/// Whether the runtime at `root` is recorded on another engine than `engine`.
fn is_superseded(engine: hyperv::Backend, root: &Path) -> bool {
    active_engine(root).is_some_and(|active| active != engine)
}

/// Returns once this home's runtime is on another engine than `engine`: what serves
/// that one ends.
async fn superseded(engine: hyperv::Backend) {
    while !is_superseded(engine, &root()) {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

/// Moves the runtime at `root` to `engine`, which is set up and not started yet:
/// `stop_other` stops the other engine when it is set up too (`other`), and then
/// `engine` is recorded. A failure leaves the record as it was. Returns whether the
/// other engine was stopped.
#[cfg(feature = "lume")]
async fn activate<Fut>(
    root: &Path,
    engine: hyperv::Backend,
    other: setup::State,
    stop_other: impl FnOnce() -> Fut,
) -> Result<bool>
where
    Fut: Future<Output = Result<()>>,
{
    if active_engine(root) == Some(engine) {
        return Ok(false);
    }
    let stops = other.exists();
    if stops {
        stop_other().await?;
    }
    host::write_durable(
        &engine_file(root),
        format!("{}\n", engine.as_str()).as_bytes(),
    )?;
    Ok(stops)
}

/// [`activate`] for this home. The pipe has one name for both engines, so the new one
/// is not started before every process stopped serving the old one's.
#[cfg(feature = "lume")]
async fn activate_windows(engine: hyperv::Backend) -> Result<()> {
    use hyperv::Backend;
    let (other, state) = match engine {
        Backend::Hyperv => (Backend::Wsl, wsl::state()),
        _ => (Backend::Hyperv, hyperv::state()),
    };
    let stop_other = || async {
        if other == Backend::Hyperv
            && let hyperv::Probe::Unavailable(why) = hyperv::probe().await
        {
            // It may be why the runtime moves to WSL.
            tracing::warn!("the runtime's Hyper-V virtual machine was not stopped: {why}");
            disconnect_windows();
            return Ok(());
        }
        let failed = |why: String| {
            VmmError::other(format!(
                "the built-in Linux runtime cannot move to {}: stopping it on {}: {why}",
                engine.as_str(),
                other.as_str()
            ))
        };
        stop_windows_engine(other)
            .await
            .map_err(|e| failed(e.to_string()))?;
        // Ending a distribution reports no failure (WSL may be turned off by now).
        if other == Backend::Wsl
            && let Ok(running) = wsl::list(&wsl::WslExe, true).await
            && running.contains(&wsl::distro())
        {
            return Err(failed(format!("{} still runs", wsl::distro())));
        }
        Ok(())
    };
    if !activate(&root(), engine, state, stop_other).await? {
        return Ok(());
    }
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    while wsl::pipe_exists() {
        if tokio::time::Instant::now() > deadline {
            return Err(VmmError::other(format!(
                "the built-in Linux runtime moved to {}, but another Cua process still serves \
                 its engine on {}: quit the other Cua programs and try again",
                engine.as_str(),
                other.as_str()
            )));
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    Ok(())
}

/// Drops what this process holds of the engine: its pipe, its forwarded ports, its
/// address and when it last answered.
fn disconnect_windows() {
    hyperv::disconnect();
    *WINDOWS_VERIFIED.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Stops `engine` and the Spaces on it, and drops what this process holds of it.
async fn stop_windows_engine(engine: hyperv::Backend) -> Result<()> {
    if engine == hyperv::Backend::Hyperv {
        *WINDOWS_VERIFIED.lock().unwrap_or_else(|e| e.into_inner()) = None;
        // It logs in at the address once more before it drops it.
        return hyperv::stop().await;
    }
    disconnect_windows();
    wsl::terminate(&wsl::WslExe, &wsl::distro()).await;
    Ok(())
}

/// Whether the VM as it runs now shares the host directory `path` (Lima's
/// configuration of the running instance names the share it is in): one that
/// booted under an older cua may lack a share this version has.
pub fn shares_now(path: &Path) -> bool {
    if cfg!(windows) {
        return false;
    }
    let Some(share) = share_of(path) else {
        return false;
    };
    let Ok(y) = std::fs::read_to_string(instance_dir().join("lima.yaml")) else {
        return false;
    };
    y.contains(&share.path.display().to_string())
}

/// The VM runs and its Docker engine answers on [`socket`].
pub fn running() -> bool {
    #[cfg(windows)]
    {
        if !wsl::pipe_exists() {
            if windows_runtime() == Some(hyperv::Backend::Hyperv) {
                hyperv::reattach();
                // A short-lived command (cua sb ls, cua sb exec) has no later
                // call to find the pipe: wait for the reattach it just started
                // (a PowerShell look at the VM, a few seconds).
                wait_for_pipe(std::time::Duration::from_secs(25));
            } else {
                wsl::reattach();
            }
        }
        wsl::pipe_exists()
    }
    #[cfg(unix)]
    {
        std::os::unix::net::UnixStream::connect(socket()).is_ok()
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

/// Polls for the engine's pipe up to `limit`, on a multi-thread runtime only (the
/// reattach runs as a task of the same runtime: a current-thread one would never
/// let it run while this waits).
#[cfg(windows)]
fn wait_for_pipe(limit: std::time::Duration) {
    use tokio::runtime::{Handle, RuntimeFlavor};
    let Ok(rt) = Handle::try_current() else {
        return;
    };
    if rt.runtime_flavor() != RuntimeFlavor::MultiThread {
        return;
    }
    tokio::task::block_in_place(|| {
        let end = std::time::Instant::now() + limit;
        while !wsl::pipe_exists() && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    });
}

/// What the idle check finds in the runtime VM ([`idle_verdict`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleVerdict {
    /// Nothing needs the VM: it may stop.
    Stop,
    /// A warm-pool shape the host keeps warm on purpose holds it up.
    KeptWarm,
    /// This many Linux Spaces (or jobs) run in it.
    InUse(usize),
}

/// Whether the runtime VM may stop. `spaces` are its containers as
/// `(name, active)` (running or paused), `members` its warm-pool members as
/// `(name, keep, running)`. Warm-pool members are not Spaces in use (an
/// idle host stops the VM anyway; the pool refills on the next create)
/// unless their shape is kept warm on purpose (`pool.warm`).
pub fn idle_verdict(spaces: &[(&str, bool)], members: &[(&str, bool, bool)]) -> IdleVerdict {
    if members.iter().any(|(_, keep, running)| *keep && *running) {
        return IdleVerdict::KeptWarm;
    }
    let in_use = spaces
        .iter()
        .filter(|(name, active)| *active && !members.iter().any(|(m, _, _)| m == name))
        .count();
    if in_use > 0 {
        IdleVerdict::InUse(in_use)
    } else {
        IdleVerdict::Stop
    }
}

/// What a request to stop the runtime VM now did ([`ManagedContainers::stop_now`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuntimeStop {
    /// It was not running.
    NotRunning,
    /// It stopped.
    Stopped,
    /// It keeps running for this many Linux Spaces.
    KeptForSpaces(usize),
    /// It keeps running for warm Spaces the host keeps ready.
    KeptWarm,
    /// An operation on the engine is in flight; nothing was stopped.
    Busy,
    /// Stopping it failed; it may still run.
    Failed(String),
}

impl RuntimeStop {
    /// What `cua daemon stop` tells the user when the VM keeps running:
    /// one sentence saying why and when it stops. `None` when it stopped
    /// or was not running (or a stop failed: that is logged, not a state
    /// the user acts on).
    pub fn keeps_running_sentence(&self) -> Option<String> {
        match self {
            Self::KeptForSpaces(n) if *n > 0 => Some(format!(
                "the Linux runtime keeps running for {n} Space{}; it stops when {}",
                if *n == 1 { "" } else { "s" },
                if *n == 1 { "it does" } else { "they do" }
            )),
            Self::KeptWarm => Some(
                "the Linux runtime keeps running for the Spaces this host keeps warm; it stops \
                 when that setting is removed"
                    .into(),
            ),
            _ => None,
        }
    }
}

const SHUTDOWN_NOTE: &str = "shutdown-note";

/// Leaves what a stopping daemon did to the runtime VM for the command that
/// asked it to stop ([`take_shutdown_note`]): the sentence when the VM keeps
/// running, nothing otherwise.
pub fn record_shutdown(stop: &RuntimeStop) {
    record_shutdown_in(&root(), stop);
}

fn record_shutdown_in(dir: &Path, stop: &RuntimeStop) {
    let file = dir.join(SHUTDOWN_NOTE);
    match stop.keeps_running_sentence() {
        Some(s) => {
            let _ = std::fs::create_dir_all(dir);
            let _ = std::fs::write(file, s);
        }
        None => {
            let _ = std::fs::remove_file(file);
        }
    }
}

/// The note [`record_shutdown`] left, removed as it is read.
pub fn take_shutdown_note() -> Option<String> {
    take_shutdown_note_in(&root())
}

fn take_shutdown_note_in(dir: &Path) -> Option<String> {
    let file = dir.join(SHUTDOWN_NOTE);
    let s = std::fs::read_to_string(&file).ok()?;
    let _ = std::fs::remove_file(file);
    Some(s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Lima's sockets live in the VM's directory and must fit a Unix socket
/// path (104 bytes on macOS, with the suffix Lima adds).
fn check_path_length() -> Result<()> {
    let longest = instance_dir().join("ssh.sock.1234567890123456");
    let len = longest.as_os_str().len();
    if len >= 104 {
        return Err(VmmError::other(format!(
            "the built-in Linux runtime cannot run from {} (its path is {len} bytes; Unix \
             sockets allow 103): set CUA_HOME to a shorter directory",
            root().display()
        )));
    }
    Ok(())
}

/// Container names the engine had when the VM last stopped: their Spaces
/// are stopped, not gone, while the VM is down.
fn stopped_names_file() -> PathBuf {
    root().join("stopped-spaces.json")
}

fn stopped_names() -> Vec<String> {
    std::fs::read(stopped_names_file())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// The pinned Colima and Lima, once installed and checked.
#[derive(Clone, Debug)]
struct Tools {
    colima: PathBuf,
    bin: PathBuf,
    lima_bin: PathBuf,
}

/// Written last, once every tool passed its checks.
const VERIFIED: &str = ".verified";

fn installed_tools() -> Option<Tools> {
    let d = tools_dir();
    let t = Tools {
        colima: d.join("bin/colima"),
        bin: d.join("bin"),
        lima_bin: d.join("lima/bin"),
    };
    (t.colima.is_file() && t.lima_bin.join("limactl").is_file() && d.join(VERIFIED).is_file())
        .then_some(t)
}

/// The no-op `docker` Colima's docker runtime asks for (it only manages
/// Docker contexts with it, which cua never wants).
const DOCKER_SHIM: &str = "#!/bin/sh\n# Cua's built-in Linux runtime: Colima manages Docker contexts with this\n# command; cua uses none, so it does nothing.\nexit 0\n";

/// The profile Colima starts the VM from. (The disk is a `start` flag:
/// Colima does not read `diskImage` from its profile.)
pub fn profile_yaml(arch: &str, cpus: u32, memory_gib: u32) -> String {
    profile_yaml_sharing(arch, cpus, memory_gib, &[])
}

/// [`profile_yaml`] sharing `shares` (over virtiofs, at the same paths in
/// the VM; the host enforces a read-only one). None: no `mounts:` key at all
/// (an empty list would make Colima mount the home directory).
pub fn profile_yaml_sharing(arch: &str, cpus: u32, memory_gib: u32, shares: &[Share]) -> String {
    let mut y = profile_base(arch, cpus, memory_gib);
    if !shares.is_empty() {
        y.push_str("mountType: virtiofs\nmounts:\n");
        for s in shares {
            // Lima's YAML takes a JSON string (paths with spaces, quotes).
            let loc = serde_json::to_string(&s.path.display().to_string()).unwrap_or_default();
            y.push_str(&format!(
                "  - location: {loc}\n    writable: {}\n",
                s.writable
            ));
        }
    }
    y
}

fn profile_base(arch: &str, cpus: u32, memory_gib: u32) -> String {
    format!(
        "# Written by cua (cua_vmm::managed) before every start.\n\
         cpu: {cpus}\n\
         memory: {memory_gib}\n\
         disk: 60\n\
         rootDisk: 20\n\
         arch: {arch}\n\
         runtime: docker\n\
         autoActivate: false\n\
         hostname: cua-runtime\n\
         vmType: vz\n\
         rosetta: false\n\
         binfmt: false\n\
         nestedVirtualization: false\n\
         sshConfig: false\n\
         forwardAgent: false\n\
         portForwarder: ssh\n\
         network:\n  address: false\n\
         kubernetes:\n  enabled: false\n\
         forceDiskImage: true\n\
         docker:\n  default-runtime: runsc\n  runtimes:\n    runsc:\n      path: /usr/local/bin/runsc\n      \
         runtimeArgs:\n        - --allow-suid\n        - --overlay2=none\n        - --host-uds=create\n    \
         cua-runsc:\n      path: /usr/local/lib/cua/cua-runsc\n      runtimeArgs:\n        - --allow-suid\n"
    )
}

/// Environment overrides of the runtime VM's size (CPUs, GiB of memory).
pub const CPUS_ENV: &str = "CUA_RUNTIME_LINUX_CPUS";
pub const MEMORY_ENV: &str = "CUA_RUNTIME_LINUX_MEMORY_GIB";

/// The default CPUs: up to 4 (Spaces share them; a CPU limit is a ceiling,
/// so sharing them is safe).
const DEFAULT_CPUS: u32 = 4;
/// The memory when the Mac's is unknown.
const DEFAULT_MEMORY_GIB: u32 = MIN_GIB;
/// The smallest VM (the size it had before it was sized from the Mac).
pub const MIN_GIB: u32 = 4;
/// The largest VM a default sizing gives (a setting may give more).
pub const MAX_GIB: u32 = 32;

/// The default memory: 75% of this Mac's, at most [`MAX_GIB`] and at
/// least [`MIN_GIB`] ([`MIN_GIB`] when it is unknown). Memory is a large
/// ceiling rather than a size picked for the Spaces: every Space's
/// container may use its whole limit, and Virtualization.framework backs
/// guest memory only as the guest touches it (a 48 GiB VM idles at about
/// 1.9 GB on the host), so a large VM costs little and the guest kernel
/// does not kill a Space when the Spaces' limits add up to more than 4 GiB.
pub fn ceiling_gib(host_gib: Option<u32>) -> u32 {
    host_gib
        .map(|m| (m * 3 / 4).min(MAX_GIB))
        .unwrap_or(MIN_GIB)
        .max(MIN_GIB)
}
/// Memory the Mac always keeps for itself, whatever the setting says.
const HOST_RESERVE_GIB: u32 = 4;

/// What the runtime VM gets: the environment (`CUA_RUNTIME_LINUX_CPUS`,
/// `CUA_RUNTIME_LINUX_MEMORY_GIB`), else `[runtime] linux_cpus` and
/// `linux_memory_gib` in `~/.cua/config.toml`, else up to 4 CPUs and
/// [`ceiling_gib`] of memory. A machine that provides Spaces to others sets these to most of
/// itself (`cua host setup --profile spare`); every Space then shares that
/// VM. Read before every boot: a change applies when the VM next starts.
fn vm_size() -> (u32, u32) {
    let host_cpus = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(DEFAULT_CPUS);
    let config = host::cua_home().join("config.toml");
    let (cfg_cpus, cfg_mem) = size_from_config(&config);
    let cpus = env_u32(CPUS_ENV).or(cfg_cpus);
    let mem = env_u32(MEMORY_ENV).or(cfg_mem);
    clamp_size(cpus, mem, host_cpus, host_memory_gib())
}

/// The VM size for the requested `cpus` and `mem` (GiB), defaults filled
/// in and kept within the host: at most every CPU, and memory leaving
/// [`HOST_RESERVE_GIB`] to the host.
fn clamp_size(
    cpus: Option<u32>,
    mem: Option<u32>,
    host_cpus: u32,
    host_mem: Option<u32>,
) -> (u32, u32) {
    let host_cpus = host_cpus.max(1);
    let cpus = cpus
        .unwrap_or(DEFAULT_CPUS.min(host_cpus))
        .clamp(1, host_cpus);
    let max_mem = host_mem
        .map(|m| m.saturating_sub(HOST_RESERVE_GIB).max(2))
        .unwrap_or(u32::MAX);
    let mem = mem
        .unwrap_or_else(|| ceiling_gib(host_mem))
        .clamp(2, max_mem.max(2));
    (cpus, mem)
}

fn env_u32(key: &str) -> Option<u32> {
    std::env::var(key)
        .ok()?
        .trim()
        .parse()
        .ok()
        .filter(|v| *v > 0)
}

/// `[runtime] linux_cpus` and `linux_memory_gib` in `path`.
fn size_from_config(path: &Path) -> (Option<u32>, Option<u32>) {
    let Some(doc) = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| t.parse::<toml_edit::DocumentMut>().ok())
    else {
        return (None, None);
    };
    let get = |k: &str| {
        let item = doc.get("runtime")?.get(k)?;
        item.as_integer()
            .and_then(|v| u32::try_from(v).ok())
            .or_else(|| item.as_str()?.trim().parse().ok())
            .filter(|v| *v > 0)
    };
    (get("linux_cpus"), get("linux_memory_gib"))
}

/// The size a machine dedicated to Spaces gives the runtime VM: every CPU
/// and three quarters of its memory (the rest stays with macOS).
fn dedicated_size(host_cpus: u32, host_mem: Option<u32>) -> (u32, u32) {
    let mem = host_mem.map(|m| m * 3 / 4).unwrap_or(DEFAULT_MEMORY_GIB);
    clamp_size(Some(host_cpus), Some(mem), host_cpus, host_mem)
}

/// Gives the runtime VM most of this machine, for a spare machine that
/// provides Spaces (`cua host setup --profile spare`): writes
/// `[runtime] linux_cpus` and `linux_memory_gib` to `config` unless the
/// owner already set either, to whatever value. Returns the size written, if
/// any. It applies when the VM next starts.
///
/// Everything else in `config` is kept. One that cannot be read or edited
/// (not TOML, no permission, `runtime` is not a table) is an error and stays
/// as it is.
pub fn dedicate_to_spaces(config: &Path) -> Result<Option<(u32, u32)>> {
    let file = config_target(config)?;
    let mut doc = read_config(&file)?;
    let runtime = doc
        .entry("runtime")
        .or_insert_with(toml_edit::table)
        .as_table_like_mut()
        .ok_or_else(|| {
            VmmError::Invalid(format!("{}: `runtime` is not a table", config.display()))
        })?;
    if runtime.contains_key("linux_cpus") || runtime.contains_key("linux_memory_gib") {
        return Ok(None);
    }
    let host_cpus = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(DEFAULT_CPUS);
    let (cpus, mem) = dedicated_size(host_cpus, host_memory_gib());
    runtime.insert("linux_cpus", toml_edit::value(i64::from(cpus)));
    runtime.insert("linux_memory_gib", toml_edit::value(i64::from(mem)));
    replace_config(&file, doc.to_string().as_bytes()).map_err(|e| config_error(&file, e))?;
    Ok(Some((cpus, mem)))
}

/// `e` with the config file it is about.
fn config_error(path: &Path, e: std::io::Error) -> VmmError {
    std::io::Error::new(e.kind(), format!("{}: {e}", path.display())).into()
}

/// The file `config` names: where it points when it is a symlink (a config
/// kept in a dotfiles directory), so replacing the file keeps the link. A
/// link to nothing is an error, not an empty config.
fn config_target(config: &Path) -> Result<PathBuf> {
    match std::fs::symlink_metadata(config) {
        Ok(m) if m.is_symlink() => {
            std::fs::canonicalize(config).map_err(|e| config_error(config, e))
        }
        Ok(_) => Ok(config.to_path_buf()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(config.to_path_buf()),
        Err(e) => Err(config_error(config, e)),
    }
}

/// The config file at `path` for editing. Only a missing file is an empty
/// one: writing back a config that could not be read would erase it.
fn read_config(path: &Path) -> Result<toml_edit::DocumentMut> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(config_error(path, e)),
    };
    text.parse()
        .map_err(|e| VmmError::Invalid(format!("{}: {e}", path.display())))
}

/// Replaces the config file at `path` with `data` in one step: a synced
/// temporary file beside it is renamed over it, so a reader, a crash or a
/// full disk finds the old contents or the new ones, never a cut-off file.
/// An existing file keeps its mode and owner, and a read-only one is refused;
/// a new one is the owner's alone.
fn replace_config(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    std::fs::create_dir_all(dir)?;
    // Created exclusively under a random name (a planted file or link is
    // never followed), and removed on drop unless it is renamed.
    let mut tmp = tempfile::Builder::new()
        .prefix(".config.toml.")
        .suffix(".tmp")
        .tempfile_in(dir)?;
    tmp.write_all(data)?;
    match std::fs::metadata(path) {
        Ok(old) if old.permissions().readonly() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "the file is read-only",
            ));
        }
        Ok(old) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                let new = tmp.as_file().metadata()?;
                if (old.uid(), old.gid()) != (new.uid(), new.gid()) {
                    std::os::unix::fs::fchown(tmp.as_file(), Some(old.uid()), Some(old.gid()))?;
                }
            }
            tmp.as_file().set_permissions(old.permissions())?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    // Makes the rename itself durable. The new config is already in place, so
    // a file system that cannot sync a directory is no failure.
    #[cfg(unix)]
    let _ = std::fs::File::open(dir).and_then(|d| d.sync_all());
    Ok(())
}

/// This Mac's memory in GiB (`hw.memsize`).
fn host_memory_gib() -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        let mut size: u64 = 0;
        let mut len = std::mem::size_of::<u64>();
        let name = c"hw.memsize";
        // SAFETY: sysctlbyname writes at most `len` bytes into `size`.
        let rc = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                (&mut size as *mut u64).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc == 0 {
            return u32::try_from(size >> 30).ok();
        }
        None
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// A `colima` command that sees only cua's own Colima, Lima and VM.
fn colima(tools: &Tools) -> tokio::process::Command {
    let mut c = tokio::process::Command::new(&tools.colima);
    c.env_clear()
        .env("HOME", home())
        .env("COLIMA_HOME", vm_dir())
        .env("LIMA_HOME", vm_dir().join("_lima"))
        .env("DOCKER_CONFIG", home().join(".docker"))
        .env(
            "PATH",
            format!(
                "{}:{}:/usr/bin:/bin:/usr/sbin:/sbin",
                tools.bin.display(),
                tools.lima_bin.display()
            ),
        )
        .env("TMPDIR", std::env::temp_dir());
    for k in ["USER", "LOGNAME", "LANG"] {
        if let Some(v) = std::env::var_os(k) {
            c.env(k, v);
        }
    }
    c.stdin(std::process::Stdio::null());
    c
}

async fn run_colima(tools: &Tools, args: &[&str], secs: u64) -> Result<String> {
    run_colima_with(tools, args, &[], secs).await
}

/// [`run_colima`] with `input` as its standard input.
async fn run_colima_with(tools: &Tools, args: &[&str], input: &[u8], secs: u64) -> Result<String> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt as _;
    let mut c = colima(tools);
    c.args(["--profile", PROFILE]).args(args);
    c.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if !input.is_empty() {
        c.stdin(Stdio::piped());
    }
    // Without the rest of a script it may carry.
    let what = args.join(" ");
    let what = what.lines().next().unwrap_or_default();
    let run = async {
        let mut child = c.spawn()?;
        let stdin = child.stdin.take();
        let send = async {
            if let Some(mut stdin) = stdin {
                // A command that stops reading says why in its own exit.
                let _ = stdin.write_all(input).await;
                let _ = stdin.shutdown().await;
            }
        };
        tokio::join!(send, child.wait_with_output()).1
    };
    let out = tokio::time::timeout(std::time::Duration::from_secs(secs), run)
        .await
        .map_err(|_| VmmError::other(format!("colima {what} timed out after {secs}s")))??;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(VmmError::other(format!(
            "colima {what}: {}",
            last_error(&String::from_utf8_lossy(&out.stderr))
        )))
    }
}

/// Colima's last `fatal`/`error` message, else its last line.
fn last_error(stderr: &str) -> String {
    let lines: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).collect();
    let pick = lines
        .iter()
        .rev()
        .find(|l| l.contains("level=fatal") || l.contains("level=error"))
        .or(lines.last())
        .copied()
        .unwrap_or("failed");
    match pick.find("msg=") {
        Some(i) => pick[i + 4..].trim().trim_matches('"').to_string(),
        None => pick.trim().to_string(),
    }
}

/// How far a boot is, from Colima's log line (it prints no progress).
pub fn boot_fraction(line: &str) -> Option<f64> {
    const STEPS: &[(&str, f64)] = &[
        ("starting colima", 0.05),
        ("creating and starting", 0.1),
        ("Starting VZ", 0.3),
        ("SSH Local Port", 0.5),
        ("Guest agent is running", 0.65),
        ("final requirement", 0.75),
        ("READY", 0.85),
        ("provisioning", 0.9),
        ("starting ...", 0.95),
        ("msg=done", 1.0),
    ];
    STEPS
        .iter()
        .rev()
        .find(|(needle, _)| line.contains(needle))
        .map(|(_, f)| *f)
}

/// One setup at a time in this process (a second create waits for it).
static SETUP: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Words on the create while the runtime is being set up.
pub const SETTING_UP: &str = "Setting up the Linux runtime";

/// Sets up and boots the built-in runtime when it is not running; its
/// engine endpoint. The downloads and the boot are the running create's
/// progress.
#[cfg(feature = "lume")]
pub async fn ensure() -> Result<String> {
    if cfg!(windows) {
        return ensure_windows().await;
    }
    let Some(_one) = settled(&SETUP, || UPDATED.initialized() && running()).await else {
        return Ok(endpoint());
    };
    if running() {
        update_running_vm_once().await?;
        return Ok(endpoint());
    }
    if !supported() {
        return Err(VmmError::missing(
            "a container engine",
            "the built-in Linux runtime runs on macOS and Windows; install Docker",
        ));
    }
    // Its VM would never start here: say so now, not after a minute of
    // retries ending in "exit status 1".
    if host::mac_virtualization_supported() == Some(false) {
        return Err(VmmError::other(
            cua_create_failure::preflight::MAC_UNSUPPORTED,
        ));
    }
    check_path_length()?;
    let started = std::time::Instant::now();
    let fresh = !exists();
    let mut dl = Downloads::new(
        if installed_tools().is_none() {
            colima_pin().size + lima_pin().size
        } else {
            0
        } + if fresh { disk_pin().size } else { 0 },
    );
    let tools = ensure_tools(&mut dl).await?;
    let disk = if fresh {
        Some(ensure_disk(&mut dl).await?)
    } else {
        None
    };
    let (cpus, mem) = vm_size();
    let arch = if cfg!(target_arch = "x86_64") {
        "x86_64"
    } else {
        "aarch64"
    };
    let profile_dir = vm_dir().join(PROFILE);
    std::fs::create_dir_all(&profile_dir)?;
    std::fs::create_dir_all(home())?;
    // The directories exist before the VM shares them.
    let shares = shares();
    for d in shares.iter().map(|s| &s.path) {
        if !d.is_dir() {
            std::fs::create_dir_all(d)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700))?;
            }
        }
    }
    std::fs::write(
        profile_dir.join("colima.yaml"),
        profile_yaml_sharing(arch, cpus, mem, &shares),
    )?;
    boot(&tools, disk.as_deref()).await?;
    wait_engine().await?;
    // The VM runs cua's disk (gVisor baked in), not one Colima chose.
    // The same call keeps pointer authentication off in its kernel from
    // the next boot on ([`AFTER_BOOT`]).
    if let Err(e) = run_colima(&tools, &["ssh", "--", "sudo", "sh", "-c", AFTER_BOOT], 60).await {
        return Err(VmmError::other(format!(
            "the built-in Linux runtime booted without gVisor ({e}); remove it (Remove host \
             setup) and try again"
        )));
    }
    install_vfs_trim(&tools).await;
    trust_host_cas(&tools, CaCheck::IfChanged).await?;
    // Up to date: a later call must not restart Docker under this one's work.
    let _ = UPDATED.set(());
    if let Some(d) = disk {
        // Lima unpacked it into the VM's own disk: the download and Lima's
        // copy of it are not needed again.
        let _ = std::fs::remove_file(d);
        let _ = std::fs::remove_dir_all(home().join("Library/Caches"));
    }
    let _ = std::fs::remove_file(stopped_names_file());
    tracing::info!(
        fresh,
        cpus,
        memory_gib = mem,
        secs = started.elapsed().as_secs_f64(),
        "built-in Linux runtime is up"
    );
    Ok(endpoint())
}

/// When the Windows runtime last answered a check, and the engine it was on.
static WINDOWS_VERIFIED: std::sync::Mutex<Option<(std::time::Instant, hyperv::Backend)>> =
    std::sync::Mutex::new(None);

/// Notes that the runtime answers on `engine` now.
#[cfg(feature = "lume")]
fn windows_verified(engine: hyperv::Backend) {
    *WINDOWS_VERIFIED.lock().unwrap_or_else(|e| e.into_inner()) =
        Some((std::time::Instant::now(), engine));
}

/// Whether the last check (`verified`) still stands: it is under 30 s old, the runtime
/// at `root` has not moved to another engine since, and `setting` does not ask for
/// another one.
#[cfg(feature = "lume")]
fn still_verified(
    verified: Option<(std::time::Instant, hyperv::Backend)>,
    setting: hyperv::Backend,
    root: &Path,
) -> bool {
    verified.is_some_and(|(at, engine)| {
        at.elapsed() < std::time::Duration::from_secs(30)
            && (setting == hyperv::Backend::Auto || setting == engine)
            && !is_superseded(engine, root)
    })
}

/// [`ensure`] on Windows: this home's WSL 2 distribution is imported and
/// set up when it is not, or upgraded ([`wsl::set_up`]), Docker is started in it, and
/// its pipe is served. Each step is skipped when it is already done, so
/// calling it again is cheap and safe; the answer is checked at most every
/// 30 s, unless the engine changed ([`still_verified`]).
#[cfg(feature = "lume")]
async fn ensure_windows() -> Result<String> {
    use crate::progress::{Phase, Progress, report};
    let fresh_enough = || {
        let verified = *WINDOWS_VERIFIED.lock().unwrap_or_else(|e| e.into_inner());
        still_verified(verified, hyperv::Backend::current(), &root())
    };
    if wsl::pipe_exists() && fresh_enough() {
        return Ok(endpoint());
    }
    let _one = SETUP.lock().await;
    if wsl::pipe_exists() && fresh_enough() {
        return Ok(endpoint());
    }
    let _alone = setup::lock(&root()).await?;
    let w = wsl::WslExe;
    let name = wsl::distro();
    let step = |text: &str, f: f64| {
        report(
            Progress::phase(Phase::Preparing)
                .detail(format!("{SETTING_UP}: {text}"))
                .fraction(f),
        )
    };
    step("checking the Windows runtime", 0.0);
    let wsl_probe = wsl::probe(&w).await;
    if windows_engine(&wsl_probe).await? == hyperv::Backend::Hyperv {
        return ensure_windows_hyperv(&step).await;
    }
    if let wsl::Probe::Unavailable(why) = wsl_probe {
        return Err(VmmError::other(format!(
            "the built-in Linux runtime cannot run here: {why}"
        )));
    }
    let pin = wsl::rootfs_pin();
    let file = root().join("downloads").join(format!(
        "ubuntu-base-{}-{}.tar.gz",
        wsl::BASE_VERSION,
        &pin.sha256[..8]
    ));
    let rootfs = || async {
        std::fs::create_dir_all(file.parent().expect("has a parent"))?;
        crate::disk::ensure_space(
            &root(),
            wsl::SETUP_DISK_BYTES,
            "set up the built-in Linux runtime",
        )?;
        let mut dl = Downloads::new(pin.size);
        download(pin, None, &file, &mut dl).await?;
        Ok(file.clone())
    };
    wsl::set_up(&w, &name, &wsl::install_dir(), rootfs, &step).await?;
    let _ = std::fs::remove_file(&file);
    activate_windows(hyperv::Backend::Wsl).await?;
    step("starting Docker", 0.9);
    wsl::start_engine(&w, &name).await?;
    wsl::serve_pipe()?;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while !wsl::pipe_exists() {
        if tokio::time::Instant::now() > deadline {
            return Err(VmmError::other(
                "the built-in Linux runtime's engine is up but its pipe did not open",
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let _ = std::fs::remove_file(stopped_names_file());
    windows_verified(hyperv::Backend::Wsl);
    if let Some(note) = wsl::low_space_note(&root()) {
        tracing::warn!("{note}");
    }
    Ok(endpoint())
}

/// Which engine the Windows runtime uses now ([`hyperv::Backend::Wsl`] or
/// [`hyperv::Backend::Hyperv`], never `Auto`): the setting when it names one;
/// otherwise the one this home already set up, else WSL 2 when it works, else
/// Hyper-V when it does (Windows Server has no WSL 2), else WSL 2 (whose
/// reason is the one the person is told).
#[cfg(feature = "lume")]
async fn windows_engine(wsl_probe: &wsl::Probe) -> Result<hyperv::Backend> {
    use hyperv::Backend;
    Ok(match Backend::current() {
        Backend::Wsl => Backend::Wsl,
        Backend::Hyperv => match hyperv::probe().await {
            hyperv::Probe::Unavailable(why) => {
                return Err(VmmError::other(format!(
                    "the built-in Linux runtime is set to Hyper-V and cannot run here: {why}"
                )));
            }
            hyperv::Probe::Available { .. } => Backend::Hyperv,
        },
        Backend::Auto => {
            if let Some(there) = windows_runtime() {
                there
            } else if matches!(wsl_probe, wsl::Probe::Available { .. }) {
                Backend::Wsl
            } else if matches!(hyperv::probe().await, hyperv::Probe::Available { .. }) {
                Backend::Hyperv
            } else {
                Backend::Wsl
            }
        }
    })
}

/// [`ensure_windows`] on Hyper-V: this home's VM is made when it is not
/// or upgraded ([`hyperv::set_up`]), started, and its pipe served.
#[cfg(feature = "lume")]
async fn ensure_windows_hyperv(step: &(dyn Fn(&str, f64) + Send + Sync)) -> Result<String> {
    if let hyperv::Probe::Unavailable(why) = hyperv::probe().await {
        return Err(VmmError::other(format!(
            "the built-in Linux runtime cannot run here: {why}"
        )));
    }
    let dir = hyperv::dir();
    let fixed = || hyperv::fixed_disk(&dir, step);
    let seed = hyperv::set_up(&hyperv::WindowsPowerShell, &dir, fixed, step).await?;
    activate_windows(hyperv::Backend::Hyperv).await?;
    hyperv::start_engine(seed.as_deref(), step).await?;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while !wsl::pipe_exists() {
        if tokio::time::Instant::now() > deadline {
            return Err(VmmError::other(
                "the built-in Linux runtime's engine is up but its pipe did not open",
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let _ = std::fs::remove_file(stopped_names_file());
    windows_verified(hyperv::Backend::Hyperv);
    Ok(endpoint())
}

/// Run in the VM after every boot (as root): fails without gVisor, and on
/// arm64 boots the VM's kernel with `arm64.nopauth` from the next boot on.
///
/// gVisor does not carry a process's pointer-authentication keys across a
/// checkpoint restore yet (gvisor#13542, fix pending upstream), so with PAC
/// on, every PAC-built program (all of Ubuntu's) in a restored Space dies
/// with SIGILL. With it off, PAC's instructions are no-ops for every
/// program in this VM: the Spaces' (as on x86, which has no PAC) and the
/// VM's own services (Docker, containerd and gVisor's sentry are Go, which
/// does not use PAC). gVisor remains the isolation boundary. It applies at
/// the VM's next boot: the VM stops when no Linux Space runs and boots
/// again on the next one; until then Spaces start cold and checkpoints are
/// filesystem-only.
pub const AFTER_BOOT: &str = r#"test -x /usr/local/bin/runsc || exit 3
if [ "$(uname -m)" = aarch64 ] && [ ! -e /etc/default/grub.d/99-cua-nopauth.cfg ]; then
  echo 'GRUB_CMDLINE_LINUX_DEFAULT="$GRUB_CMDLINE_LINUX_DEFAULT arm64.nopauth"' > /etc/default/grub.d/99-cua-nopauth.cfg
  update-grub >/dev/null 2>&1 || rm -f /etc/default/grub.d/99-cua-nopauth.cfg
fi
exit 0
"#;

/// Environment variable: the most inodes the runtime VM's guest keeps
/// cached before it drops the unused ones ([`vfs_trim_setup`]).
pub const MAX_CACHED_INODES_ENV: &str = "CUA_RUNTIME_LINUX_MAX_CACHED_INODES";

/// The default: about 10,000 host descriptors (the guest caches roughly two
/// inodes per descriptor the VM holds on the Mac).
pub const DEFAULT_MAX_CACHED_INODES: u64 = 20_000;

/// The inode limit from the environment value (default
/// [`DEFAULT_MAX_CACHED_INODES`]; at least 1,000 so the guest does not
/// thrash).
pub fn max_cached_inodes_from(value: Option<&str>) -> u64 {
    value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(DEFAULT_MAX_CACHED_INODES, |n| n.max(1_000))
}

fn max_cached_inodes() -> u64 {
    max_cached_inodes_from(std::env::var(MAX_CACHED_INODES_ENV).ok().as_deref())
}

/// Inodes the guest keeps cached while it is busy before a trim drops them
/// at once, and the level below which a quiet guest is left alone.
pub const TRIM_QUIET_FLOOR: u64 = 2_000;

/// Run in the VM after every boot (as root): installs and starts a service
/// that keeps the guest's inode cache bounded. Every two seconds it drops
/// the guest's unused dentries and inodes (`drop_caches=2`) when the cache
/// holds more than `limit` inodes, or when it holds more than
/// [`TRIM_QUIET_FLOOR`] and has stopped growing (a job finished).
///
/// Why. Apple's Virtualization framework serves the shared folders
/// (virtiofs) from the Mac's processes and keeps one host file descriptor
/// open per inode the guest has cached. A guest with gigabytes of page
/// cache never evicts them, so installing a Python or Node environment
/// grows the count to tens of thousands and a few weeks of jobs to
/// hundreds of thousands, against the roughly 262,000 the whole Mac
/// shares (`kern.maxfiles`); then `git`, `ssh` and the guest's own `uv`
/// fail with ENFILE. Dropping the unused cache releases the host
/// descriptors at once (measured: 9,179 to 91 in under a second) and loses
/// nothing: only cache, never data, and files a job holds open stay.
///
/// `vm.vfs_cache_pressure` alone does not bound it (measured: the same
/// 9,242 descriptors at 10000 as at the default 100).
pub fn vfs_trim_setup(limit: u64) -> String {
    format!(
        r#"mkdir -p /usr/local/lib/cua
cat > /usr/local/lib/cua/cua-vfs-trim <<'EOS'
#!/bin/sh
# Written by cua: keeps the host file descriptors of the shared folders bounded.
# (A proc file is read whole, by cat: a shell's byte-wise read sees pieces.)
prev=0
while :; do
  set -- $(cat /proc/sys/fs/inode-nr)
  inodes=$1
  delta=$((inodes > prev ? inodes - prev : prev - inodes))
  if [ "$inodes" -gt {limit} ] || {{ [ "$inodes" -gt {floor} ] && [ "$delta" -lt 100 ]; }}; then
    echo 2 > /proc/sys/vm/drop_caches
  fi
  prev=$inodes
  sleep 2
done
EOS
chmod 755 /usr/local/lib/cua/cua-vfs-trim
systemctl stop cua-vfs-trim 2>/dev/null
systemctl reset-failed cua-vfs-trim 2>/dev/null
systemd-run --quiet --unit=cua-vfs-trim --property=Restart=always /usr/local/lib/cua/cua-vfs-trim
"#,
        floor = TRIM_QUIET_FLOOR
    )
}

/// Installs the guest's cache trimmer ([`vfs_trim_setup`]): best effort,
/// the jobs run either way (the host file table is what is at stake).
#[cfg(feature = "lume")]
async fn install_vfs_trim(tools: &Tools) {
    let script = vfs_trim_setup(max_cached_inodes());
    if let Err(e) = run_colima(tools, &["ssh", "--", "sudo", "sh", "-c", &script], 60).await {
        tracing::warn!("the built-in Linux runtime could not start its cache trimmer: {e}");
    }
}

#[cfg(not(feature = "lume"))]
async fn install_vfs_trim(_: &Tools) {}

/// What syncing this Mac's CA certificates into the VM did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaSync {
    /// The VM's engine already had exactly these.
    Unchanged,
    /// They changed, and Docker restarted to use them.
    Restarted,
    /// They changed, and Docker takes them once nothing uses it.
    Deferred,
}

/// When [`sync_host_cas`] asks the VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaCheck {
    /// The Mac's certificates are not the ones the VM is known to have.
    IfChanged,
    /// Also when they are: its engine refused a certificate all the same.
    Again,
    /// Never: other operations use the engine, and a restart would fail them.
    Never,
}

/// Makes the VM trust the CA certificates this Mac trusts ([`ca`]), and
/// waits for its engine when that restarted it. Whether the engine trusts
/// some now: `false` when there are none, when the restart was put off, or
/// when the sync failed (best effort: Spaces whose image is already there
/// work either way). An error means the engine did not come back.
async fn trust_host_cas(tools: &Tools, check: CaCheck) -> Result<bool> {
    let synced = async {
        let cas = ca::host_cas().await?;
        Ok::<_, VmmError>((sync_host_cas(tools, &cas, check).await?, cas.is_empty()))
    };
    match synced.await {
        Ok((CaSync::Restarted, none)) => {
            wait_engine().await?;
            Ok(!none)
        }
        Ok((CaSync::Unchanged, none)) => Ok(!none),
        Ok((CaSync::Deferred, _)) => Ok(false),
        Err(e) => {
            tracing::warn!(
                "the built-in Linux runtime could not take this Mac's CA certificates: {e}"
            );
            // It may have failed partway through the restart.
            wait_engine().await?;
            Ok(false)
        }
    }
}

async fn sync_host_cas(tools: &Tools, cas: &ca::HostCas, check: CaCheck) -> Result<CaSync> {
    static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = ONE.lock().await;
    let marker = instance_dir().join(ca::MARKER);
    let has = match std::fs::read_to_string(&marker) {
        Ok(m) => Some(m),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    if !ca::needed(has.as_deref(), cas, check == CaCheck::Again) {
        return Ok(CaSync::Unchanged);
    }
    if check == CaCheck::Never {
        tracing::info!(
            "this Mac's CA certificates changed; the built-in Linux runtime takes them once no \
             other operation uses it"
        );
        return Ok(CaSync::Deferred);
    }
    std::fs::write(&marker, ca::PENDING)?;
    let args = ["ssh", "--", "sudo", "sh", "-c", ca::GUEST_SCRIPT];
    let out = run_colima_with(tools, &args, &cas.payload(), 120).await?;
    let done = ca_sync_answer(&out)?;
    match done {
        CaSync::Deferred => {
            tracing::info!(
                "this Mac's CA certificates changed; the built-in Linux runtime's engine uses \
                 them once no Linux Space runs"
            );
            return Ok(done);
        }
        CaSync::Restarted if cas.is_empty() => tracing::info!(
            "removed the CA certificates this Mac no longer trusts from the built-in Linux runtime"
        ),
        CaSync::Restarted => tracing::info!(
            "the built-in Linux runtime now trusts the CA certificates this Mac trusts"
        ),
        CaSync::Unchanged => {
            tracing::debug!("the built-in Linux runtime already had this Mac's CA certificates")
        }
    }
    std::fs::write(&marker, cas.id())?;
    Ok(done)
}

/// What [`ca::GUEST_SCRIPT`] printed.
fn ca_sync_answer(out: &str) -> Result<CaSync> {
    match out.trim() {
        "unchanged" => Ok(CaSync::Unchanged),
        "restarted" => Ok(CaSync::Restarted),
        "deferred" => Ok(CaSync::Deferred),
        other => Err(VmmError::other(format!("unexpected answer: {other}"))),
    }
}

/// Set once this process booted the VM, or updated one it found running
/// ([`update_running_vm_once`]).
static UPDATED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

/// A VM that was already running gets the trimmer (an older cua booted it
/// without) and the Mac's current CA certificates once per process, when
/// this process first finds it running. Called with [`SETUP`] held.
async fn update_running_vm_once() -> Result<()> {
    UPDATED
        .get_or_try_init(|| async {
            if let Some(tools) = installed_tools() {
                install_vfs_trim(&tools).await;
                trust_host_cas(&tools, CaCheck::IfChanged).await?;
            }
            Ok(())
        })
        .await
        .map(drop)
}

/// `None` when the runtime is `up` and nothing is setting it up, stopping it
/// or restarting its engine; else `setup`'s lock, once that is over. The
/// engine's socket answers well before a boot is done, so `up` alone does
/// not say the engine may be used.
async fn settled<'a>(
    setup: &'a tokio::sync::Mutex<()>,
    up: impl FnOnce() -> bool,
) -> Option<tokio::sync::MutexGuard<'a, ()>> {
    // `up` first: a boot it saw the socket of holds the lock, or is done.
    if up() && setup.try_lock().is_ok() {
        return None;
    }
    Some(setup.lock().await)
}

/// `colima start`, its log turned into boot progress. A VM left half-up
/// (a crash, a sleep) is stopped and started once more.
#[cfg(feature = "lume")]
async fn boot(tools: &Tools, disk: Option<&Path>) -> Result<()> {
    match start_once(tools, disk).await {
        Ok(()) => Ok(()),
        Err(first) if exists() => {
            tracing::warn!("built-in Linux runtime did not start ({first}); restarting it");
            let _ = run_colima(tools, &["stop", "--force"], 120).await;
            start_once(tools, disk).await
        }
        Err(e) => Err(e),
    }
}

#[cfg(feature = "lume")]
async fn start_once(tools: &Tools, disk: Option<&Path>) -> Result<()> {
    use crate::progress::{Phase, Progress, report};
    use tokio::io::AsyncBufReadExt as _;
    report(
        Progress::phase(Phase::Preparing)
            .detail(SETTING_UP)
            .fraction(0.0),
    );
    let mut c = colima(tools);
    c.args(["--profile", PROFILE, "start"]);
    if let Some(d) = disk {
        // The VM is created from cua's disk (not Colima's own download).
        c.arg("--disk-image").arg(d).arg("--force-disk-image");
    }
    c.stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = c.spawn()?;
    let stderr = child.stderr.take().expect("piped");
    let mut lines = tokio::io::BufReader::new(stderr).lines();
    let mut tail: Vec<String> = Vec::new();
    let mut at = 0.0;
    let read = async {
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(f) = boot_fraction(&line).filter(|f| *f > at) {
                at = f;
                report(
                    Progress::phase(Phase::Preparing)
                        .detail(SETTING_UP)
                        .fraction(f),
                );
            }
            tail.push(line);
            if tail.len() > 40 {
                tail.remove(0);
            }
        }
    };
    let status = tokio::time::timeout(std::time::Duration::from_secs(600), async {
        read.await;
        child.wait().await
    })
    .await
    .map_err(|_| VmmError::other("the built-in Linux runtime did not start within 10 minutes"))??;
    if status.success() {
        Ok(())
    } else {
        Err(VmmError::other(format!(
            "the built-in Linux runtime did not start: {}",
            last_error(&tail.join("\n"))
        )))
    }
}

/// Docker in the VM answers on the forwarded socket.
async fn wait_engine() -> Result<()> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(90);
    loop {
        if running() {
            return Ok(());
        }
        if tokio::time::Instant::now() > deadline {
            return Err(VmmError::other(
                "the built-in Linux runtime started but its Docker engine does not answer",
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
}

/// Stops the VM (its Spaces stop with it). Nothing to do when it is down.
pub async fn stop(names: &[String]) -> Result<()> {
    if cfg!(windows) {
        let _one = SETUP.lock().await;
        let _alone = setup::lock(&root()).await?;
        let Some(engine) = windows_runtime() else {
            return Ok(());
        };
        std::fs::write(stopped_names_file(), serde_json::to_vec(names)?)?;
        return stop_windows_engine(engine).await;
    }
    let Some(tools) = installed_tools() else {
        return Ok(());
    };
    if !exists() {
        return Ok(());
    }
    let _one = SETUP.lock().await;
    std::fs::write(stopped_names_file(), serde_json::to_vec(names)?)?;
    run_colima(&tools, &["stop"], 180).await.map(drop)
}

/// Deletes the built-in runtime: the VM, its disks and every download.
/// A Colima, Lima or Docker of the user's is elsewhere and stays.
pub async fn remove() -> Result<()> {
    let _one = SETUP.lock().await;
    let _alone = if cfg!(windows) {
        let alone = setup::lock(&root()).await?;
        disconnect_windows();
        // This home's distribution and VM only; the user's own are never named.
        // One that cannot be removed keeps its files: without them it would be
        // registered and never start again.
        let name = wsl::distro();
        match wsl::registration(&wsl::WslExe, &name).await {
            Ok(wsl::Registration::Absent) => {}
            Ok(_) => wsl::unregister(&wsl::WslExe, &name).await?,
            Err(e) if wsl::state() != setup::State::Empty => return Err(VmmError::other(e)),
            // No WSL here, and nothing of cua's in it.
            Err(_) => {}
        }
        hyperv::remove().await?;
        Some(alone)
    } else {
        None
    };
    if let Some(tools) = installed_tools()
        && exists()
        && let Err(e) = run_colima(&tools, &["delete", "--force", "--data"], 180).await
    {
        tracing::warn!("removing the built-in Linux runtime VM: {e}");
    }
    match std::fs::remove_dir_all(root()) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Bytes of every download of one setup, as one transfer.
struct Downloads {
    total: u64,
    done: u64,
    meter: crate::progress::Meter,
}

impl Downloads {
    fn new(total: u64) -> Self {
        Self {
            total,
            done: 0,
            meter: crate::progress::Meter::new(),
        }
    }

    fn add(&mut self, n: u64) {
        use crate::progress::{Phase, Progress, report};
        self.done += n;
        if let Some(t) = self
            .meter
            .sample_at(std::time::Instant::now(), self.done, self.total)
        {
            report(
                Progress::phase(Phase::Preparing)
                    .detail(SETTING_UP)
                    .bytes(t)
                    .fraction(self.done as f64 / self.total.max(1) as f64),
            );
        }
    }
}

/// Installs the pinned Colima and Lima when they are not there yet.
#[cfg(feature = "lume")]
async fn ensure_tools(dl: &mut Downloads) -> Result<Tools> {
    if let Some(t) = installed_tools() {
        return Ok(t);
    }
    std::fs::create_dir_all(root())?;
    crate::disk::ensure_space(&root(), 200 << 20, "set up the built-in Linux runtime")?;
    let staging = tempfile::Builder::new()
        .prefix(".install-")
        .tempdir_in(root())?;
    let s = staging.path().join("tools");
    let s = s.as_path();
    std::fs::create_dir_all(s)?;
    let colima_pin = colima_pin();
    let lima_pin = lima_pin();
    std::fs::create_dir_all(s.join("bin"))?;
    download(colima_pin, None, &s.join("bin/colima"), dl).await?;
    let lima_tgz = s.join("lima.tar.gz");
    download(lima_pin, None, &lima_tgz, dl).await?;
    std::fs::create_dir_all(s.join("lima"))?;
    host::run(
        "/usr/bin/tar",
        &[
            "-xzf",
            &lima_tgz.to_string_lossy(),
            "-C",
            &s.join("lima").to_string_lossy(),
            "bin/limactl",
            "bin/lima",
            "share/lima",
            "libexec/lima",
        ],
    )
    .await?;
    std::fs::remove_file(&lima_tgz)?;
    std::fs::write(s.join("bin/docker"), DOCKER_SHIM)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        for f in ["bin/colima", "bin/docker"] {
            std::fs::set_permissions(s.join(f), std::fs::Permissions::from_mode(0o755))?;
        }
    }
    std::fs::write(
        s.join(VERIFIED),
        format!("colima {COLIMA_VERSION}\nlima {LIMA_VERSION}\n"),
    )?;
    let target = tools_dir();
    let _ = std::fs::remove_dir_all(&target);
    std::fs::rename(s, &target)?;
    tracing::info!(dir = %target.display(), "installed the built-in Linux runtime's Colima and Lima");
    installed_tools().ok_or_else(|| VmmError::other("the built-in Linux runtime did not install"))
}

/// The runtime disk, downloaded from ghcr.io and checked against its pin.
#[cfg(feature = "lume")]
async fn ensure_disk(dl: &mut Downloads) -> Result<PathBuf> {
    let pin = disk_pin();
    let dir = root().join("disk");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("runtime-gvisor-{}.raw.gz", &pin.sha256[..12]));
    if path.is_file() && sha256_file(&path)? == pin.sha256 {
        dl.add(pin.size);
        return Ok(path);
    }
    // The disk unpacks to about 3.5 GB and grows with the images Spaces use.
    crate::disk::ensure_space(
        &dir,
        pin.size + (6 << 30),
        "set up the built-in Linux runtime",
    )?;
    let url = format!(
        "https://ghcr.io/v2/{DISK_REPOSITORY}/blobs/sha256:{}",
        pin.sha256
    );
    // A registry token is short-lived: on a slow connection it can run out
    // mid-download, and the download carries on from the same place with a new one.
    for attempt in 1..=3 {
        let token = ghcr_token().await?;
        let r = crate::fetch::fetch(
            &crate::fetch::Fetch {
                url: &url,
                bearer: Some(&token),
                size: Some(pin.size),
                sha256: pin.sha256,
            },
            &path,
            &crate::fetch::Policy::default(),
            &mut |n| dl.add(n),
        )
        .await;
        match r {
            Ok(()) => return Ok(path),
            Err(crate::fetch::FetchError::Unauthorized) if attempt < 3 => continue,
            Err(crate::fetch::FetchError::Failed(e)) => {
                return Err(VmmError::other(format!(
                    "download the built-in Linux runtime: {e}"
                )));
            }
            Err(e) => return Err(e.into()),
        }
    }
    unreachable!("the loop returns on its last try")
}

/// A pull token for [`DISK_REPOSITORY`]: anonymous, or with the
/// environment's registry credentials when they are for ghcr.io.
#[cfg(feature = "lume")]
async fn ghcr_token() -> Result<String> {
    let url =
        format!("https://ghcr.io/token?scope=repository:{DISK_REPOSITORY}:pull&service=ghcr.io");
    let mut req = http()?.get(url);
    if let Some(c) = crate::registry_auth::env_credentials("ghcr.io") {
        req = req.basic_auth(c.username, Some(c.password));
    }
    let res = req
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| VmmError::other(format!("download the built-in Linux runtime: {e}")))?;
    let body: serde_json::Value = res
        .json()
        .await
        .map_err(|e| VmmError::other(format!("download the built-in Linux runtime: {e}")))?;
    body.get("token")
        .and_then(|t| t.as_str())
        .map(str::to_string)
        .ok_or_else(|| VmmError::other("ghcr.io gave no pull token for the built-in Linux runtime"))
}

#[cfg(feature = "lume")]
fn http() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(20))
        .read_timeout(std::time::Duration::from_secs(60))
        .build()
        .map_err(|e| VmmError::other(format!("download the built-in Linux runtime: {e}")))
}

/// Downloads a pinned file to `to` (via `<to>.partial`), resuming from what
/// is there and retrying a lost connection ([`crate::fetch`]); its size and
/// SHA-256 are checked before it is renamed into place.
#[cfg(feature = "lume")]
async fn download(
    pin: Pin,
    bearer: Option<(&str, &str)>,
    to: &Path,
    dl: &mut Downloads,
) -> Result<()> {
    let (url, token) = match bearer {
        Some((u, t)) => (u, Some(t)),
        None => (pin.url, None),
    };
    crate::fetch::fetch(
        &crate::fetch::Fetch {
            url,
            bearer: token,
            size: Some(pin.size),
            sha256: pin.sha256,
        },
        to,
        &crate::fetch::Policy::default(),
        &mut |n| dl.add(n),
    )
    .await
    .map_err(|e| match e {
        crate::fetch::FetchError::Failed(e) => {
            VmmError::other(format!("download the built-in Linux runtime: {e}"))
        }
        e => e.into(),
    })
}

fn sha256_file(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read as _;
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(all(feature = "container", feature = "lume"))]
pub use engine_impl::{Choice, ManagedContainers, choose, connect_if_up};

#[cfg(all(feature = "container", feature = "lume"))]
mod engine_impl {
    use std::sync::Arc;

    use async_trait::async_trait;

    use super::*;
    use crate::container::{ContainerConfig, ContainerRuntime};
    use crate::exec::GuestExec;
    use crate::runtime::Runtime;
    use crate::types::{
        BackendKind, CheckpointInfo, ClaimIdentity, Endpoints, ImageSource, Instance,
        InstanceSummary, StartSpec, Status,
    };

    /// The engine Linux Spaces use here.
    pub enum Choice {
        /// This Mac's own engine (Docker Desktop, Colima, OrbStack, ...).
        System(Box<ContainerRuntime>),
        /// The built-in runtime (booted on demand).
        Builtin(Arc<ManagedContainers>),
    }

    /// Picks the engine for `source` without booting anything.
    pub async fn choose(cfg: ContainerConfig, source: LinuxSource) -> Result<Choice> {
        if cfg.endpoint.is_some() {
            return ContainerRuntime::connect(cfg)
                .await
                .map(|rt| Choice::System(Box::new(rt)));
        }
        let builtin = |cfg| Ok(Choice::Builtin(Arc::new(ManagedContainers::new(cfg))));
        match source {
            LinuxSource::Builtin if supported() => builtin(cfg),
            LinuxSource::Builtin => Err(VmmError::missing(
                "a container engine",
                "the built-in Linux runtime runs on macOS and Windows; set runtime.linux to auto or system",
            )),
            LinuxSource::System => ContainerRuntime::connect(cfg)
                .await
                .map(|rt| Choice::System(Box::new(rt))),
            // Once the built-in runtime exists it keeps its Spaces.
            LinuxSource::Auto if supported() && exists() => builtin(cfg),
            LinuxSource::Auto => match ContainerRuntime::connect(cfg.clone()).await {
                Ok(rt) => Ok(Choice::System(Box::new(rt))),
                Err(_) if supported() => builtin(cfg),
                Err(e) => Err(e),
            },
        }
    }

    /// The engine Linux Spaces use, when it answers now (the built-in
    /// runtime only while its VM runs). Never boots or downloads anything:
    /// for views of what is there (disk use, downloaded images).
    pub async fn connect_if_up(cfg: ContainerConfig) -> Option<ContainerRuntime> {
        choose(cfg, LinuxSource::current())
            .await
            .ok()?
            .connect_if_up()
            .await
    }

    impl Choice {
        pub async fn connect_if_up(self) -> Option<ContainerRuntime> {
            match self {
                Self::System(rt) => Some(*rt),
                Self::Builtin(rt) if running() => ContainerRuntime::connect(ContainerConfig {
                    endpoint: Some(endpoint()),
                    ..rt.cfg.clone()
                })
                .await
                .ok(),
                Self::Builtin(_) => None,
            }
        }
    }

    /// The built-in runtime as a container backend: boots the VM for
    /// anything that needs the engine, answers status and list from what
    /// it knew while the VM is down, and stops the VM once no Linux Space
    /// runs any more.
    pub struct ManagedContainers {
        cfg: ContainerConfig,
        engine: Arc<tokio::sync::Mutex<Option<Arc<ContainerRuntime>>>>,
        idle: Arc<IdleState>,
    }

    /// What the idle stop checks: operations on the engine still running,
    /// and a counter that moves on every operation (so a stop scheduled
    /// before one is called off).
    #[derive(Default)]
    struct IdleState {
        busy: std::sync::atomic::AtomicUsize,
        activity: std::sync::atomic::AtomicU64,
    }

    /// Marks an engine operation in flight until dropped.
    struct Busy(Arc<IdleState>);

    impl Drop for Busy {
        fn drop(&mut self) {
            use std::sync::atomic::Ordering::SeqCst;
            self.0.activity.fetch_add(1, SeqCst);
            self.0.busy.fetch_sub(1, SeqCst);
        }
    }

    /// How long the VM stays up after its last Linux Space went away
    /// (`CUA_RUNTIME_LINUX_IDLE_SECS`, default 120): creates that follow a
    /// delete, as a busy host's do, find it running.
    fn idle_grace() -> std::time::Duration {
        std::time::Duration::from_secs(
            std::env::var("CUA_RUNTIME_LINUX_IDLE_SECS")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(120),
        )
    }

    impl ManagedContainers {
        pub fn new(cfg: ContainerConfig) -> Self {
            Self {
                cfg,
                engine: Arc::new(tokio::sync::Mutex::new(None)),
                idle: Arc::new(IdleState::default()),
            }
        }

        fn busy(&self) -> Busy {
            use std::sync::atomic::Ordering::SeqCst;
            self.idle.busy.fetch_add(1, SeqCst);
            self.idle.activity.fetch_add(1, SeqCst);
            Busy(self.idle.clone())
        }

        /// The engine, booting the VM (and setting it up the first time).
        pub async fn engine(&self) -> Result<Arc<ContainerRuntime>> {
            let uri = ensure().await?;
            self.connect(uri).await
        }

        /// After an operation failed with `e`: whether to run it once more,
        /// because its image pull did not trust the registry's certificate
        /// and the VM trusts this Mac's CA certificates now (they changed
        /// while it ran). Docker is not restarted while another operation
        /// uses it: that one would fail.
        async fn trusts_now(&self, e: &VmmError) -> bool {
            if !cua_create_failure::untrusted_certificate(&e.to_string()) {
                return false;
            }
            let Some(tools) = installed_tools().filter(|_| cfg!(target_os = "macos")) else {
                return false;
            };
            // Held first: an operation that starts after the count below waits
            // for this in [`ensure`], and one that started before is counted.
            let _one = SETUP.lock().await;
            let trusts = trust_host_cas(&tools, self.ca_check()).await;
            // Its engine may have restarted: connect afresh.
            *self.engine.lock().await = None;
            trusts.unwrap_or_else(|e| {
                tracing::warn!("{e}");
                false
            })
        }

        /// How an operation (itself counted as busy) whose pull was refused
        /// may sync the CA certificates: not by a restart while others run.
        fn ca_check(&self) -> CaCheck {
            if self.idle.busy.load(std::sync::atomic::Ordering::SeqCst) > 1 {
                CaCheck::Never
            } else {
                CaCheck::Again
            }
        }

        /// On Windows: cua's job directories (a job member's work, data, cache
        /// and tools) are mounted into the distribution with `drvfs`
        /// (`/mnt/cua-host/<name>`), the repo cache read-only, and the mounts of
        /// `spec` name them there.
        /// Nothing else of the PC's drives is reachable.
        #[cfg(windows)]
        async fn windows_job_mounts(&self, spec: &StartSpec) -> Result<StartSpec> {
            // The engine (and with it the distribution) is up first.
            self.engine().await?;
            let home = host::cua_home();
            let mut out = spec.clone();
            for m in &mut out.mounts {
                check_shared(m)?;
                let mut names = JOB_SHARES.iter().chain([&REPO_CACHE_SHARE]);
                let Some((name, rest)) = names.find_map(|n| {
                    let root = home.join(n);
                    m.host
                        .strip_prefix(&root)
                        .ok()
                        .map(|r| (*n, r.to_path_buf()))
                }) else {
                    continue;
                };
                let root = home.join(name);
                let at = format!("{}{name}", crate::types::ENGINE_MOUNT_ROOT);
                let rel = rest.to_string_lossy().replace('\\', "/");
                let host = if rel.is_empty() {
                    at.clone()
                } else {
                    format!("{at}/{rel}")
                };
                // The caches (uv's wheels and the environments built from them, the
                // Hugging Face cache) are only used inside the Spaces: they live on the
                // distribution's own disk, many times faster than a Windows folder for
                // the thousands of small files of a PyTorch environment. The other
                // directories the host reads and writes too.
                let script = if name == "job-cache" {
                    let dir = host.replace('\'', "'\\''");
                    format!("mkdir -p '{dir}' && chmod 777 '{dir}'")
                } else {
                    std::fs::create_dir_all(&root)?;
                    let access = if name == REPO_CACHE_SHARE { "ro," } else { "" };
                    format!(
                        "mountpoint -q '{at}' || {{ mkdir -p '{at}' && \
                         mount -t drvfs '{}' '{at}' -o {access}metadata,uid=0,gid=0,umask=000; }}",
                        root.display().to_string().replace('\'', "'\\''")
                    )
                };
                let r = wsl::run_in(&wsl::WslExe, &wsl::distro(), &["sh", "-c", &script], 60)
                    .await
                    .map_err(|e| VmmError::other(format!("mounting {}: {e}", root.display())))?;
                if !r.ok() {
                    return Err(VmmError::other(format!(
                        "the built-in Linux runtime could not mount {}: {}",
                        root.display(),
                        r.stderr.trim()
                    )));
                }
                m.host = PathBuf::from(host);
            }
            Ok(out)
        }

        /// Mounts of a job member's directories: the VM shares them at the
        /// same paths (once it booted sharing them; one that did not is
        /// restarted when no Linux Space runs); any other host directory
        /// is not in the VM.
        async fn ready_for_mounts(&self, spec: &StartSpec) -> Result<()> {
            crate::types::check_mounts(crate::BackendKind::Container, &spec.mounts)?;
            if cfg!(windows) {
                // The job directories are mounted into the distribution by
                // [`windows_job_mounts`] before the Space is created.
                return Ok(());
            }
            spec.mounts.iter().try_for_each(check_shared)?;
            if !running() || spec.mounts.iter().all(|m| shares_now(&m.host)) {
                return Ok(());
            }
            // Booted before it shared them: restart it now if nothing runs
            // there (the next boot writes the profile that shares them).
            stop_now_if_idle(&self.engine, &self.cfg).await;
            if !running() {
                return Ok(());
            }
            Err(VmmError::other(
                "the built-in Linux runtime started before it shared these directories, and Linux \
                 Spaces run in it now: it shares them from its next start (it stops once no \
                 Linux Space runs)",
            ))
        }

        /// The engine when the VM is up; never boots it.
        pub async fn engine_if_running(&self) -> Option<Arc<ContainerRuntime>> {
            if !running() {
                return None;
            }
            self.connect(endpoint()).await.ok()
        }

        async fn connect(&self, uri: String) -> Result<Arc<ContainerRuntime>> {
            connect_slot(&self.engine, &self.cfg, uri).await
        }

        /// Stops the VM now, without the idle grace, when no Linux Space
        /// or kept-warm member runs in it and no engine operation is in
        /// flight: what a stopping daemon does, so the VM does not outlive
        /// it. Says what it did.
        pub async fn stop_now(&self) -> RuntimeStop {
            if self.idle.busy.load(std::sync::atomic::Ordering::SeqCst) != 0 {
                return RuntimeStop::Busy;
            }
            stop_now_if_idle(&self.engine, &self.cfg).await
        }

        /// Refuses with [`VmmError::HostCapacity`] while the host's file
        /// table is short of room for `what`, after giving back what this
        /// home can: its idle runtime VM (a VM sharing host directories
        /// holds a host descriptor per file its guest cached).
        async fn admit_files(&self, what: &str) -> Result<()> {
            let min = crate::filetable::min_free();
            let Some(table) = crate::filetable::read() else {
                return Ok(());
            };
            if crate::filetable::check(table, min).is_ok() {
                return Ok(());
            }
            if self.stop_now().await == RuntimeStop::Stopped
                && let Some(now) = crate::filetable::read()
                && crate::filetable::check(now, min).is_ok()
            {
                return Ok(());
            }
            crate::filetable::admit(what)
        }

        /// Stops the VM when none of its containers runs (or is paused),
        /// no engine operation is in flight, and nothing happened for
        /// [`idle_grace`]: checked again after the grace, in the background.
        pub async fn stop_if_idle(&self) {
            use std::sync::atomic::Ordering::SeqCst;
            let seen = self.idle.activity.load(SeqCst);
            let idle = self.idle.clone();
            let engine = self.engine.clone();
            let cfg = self.cfg.clone();
            tokio::spawn(async move {
                tokio::time::sleep(idle_grace()).await;
                if idle.busy.load(SeqCst) != 0 || idle.activity.load(SeqCst) != seen {
                    return;
                }
                stop_now_if_idle(&engine, &cfg).await;
            });
        }
    }

    async fn connect_slot(
        engine: &tokio::sync::Mutex<Option<Arc<ContainerRuntime>>>,
        cfg: &ContainerConfig,
        uri: String,
    ) -> Result<Arc<ContainerRuntime>> {
        {
            let mut slot = engine.lock().await;
            if let Some(rt) = slot.as_ref() {
                return Ok(rt.clone());
            }
            let rt = Arc::new(
                ContainerRuntime::connect(ContainerConfig {
                    endpoint: Some(uri),
                    ..cfg.clone()
                })
                .await?,
            );
            *slot = Some(rt.clone());
            Ok(rt)
        }
    }

    /// Stops the VM now when none of its containers runs (or is paused).
    async fn stop_now_if_idle(
        engine: &tokio::sync::Mutex<Option<Arc<ContainerRuntime>>>,
        cfg: &ContainerConfig,
    ) -> RuntimeStop {
        if !running() {
            return RuntimeStop::NotRunning;
        }
        let failed = |what: &str, e: VmmError| RuntimeStop::Failed(format!("{what}: {e}"));
        let rt = match connect_slot(engine, cfg, endpoint()).await {
            Ok(rt) => rt,
            Err(e) => return failed("connecting to the Linux runtime", e),
        };
        let list = match rt.list().await {
            Ok(l) => l,
            Err(e) => return failed("listing the Linux runtime's Spaces", e),
        };
        let members = match rt.pool_members().await {
            Ok(m) => m,
            Err(e) => return failed("listing the warm pool", e),
        };
        let spaces: Vec<(&str, bool)> = list
            .iter()
            .map(|s| (s.name.as_str(), s.status != Status::Stopped))
            .collect();
        let member_states: Vec<(&str, bool, bool)> = members
            .iter()
            .map(|m| (m.name.as_str(), m.keep, m.running))
            .collect();
        match idle_verdict(&spaces, &member_states) {
            IdleVerdict::KeptWarm => return RuntimeStop::KeptWarm,
            IdleVerdict::InUse(n) => return RuntimeStop::KeptForSpaces(n),
            IdleVerdict::Stop => {}
        }
        let member = |n: &str| members.iter().any(|m| m.name == n);
        for m in &members {
            if let Err(e) = rt.delete(&m.name).await {
                tracing::warn!(member = %m.name, "removing a warm-pool member before the idle stop: {e}");
                return failed("removing a warm-pool member", e);
            }
        }
        let names: Vec<String> = list
            .into_iter()
            .map(|s| s.name)
            .filter(|n| !member(n))
            .collect();
        match stop(&names).await {
            Ok(()) => {
                // The next boot is a new engine (its kernel settings, what
                // it supports): connect afresh then.
                *engine.lock().await = None;
                tracing::info!("stopped the built-in Linux runtime: no Linux Space runs");
                RuntimeStop::Stopped
            }
            Err(e) => {
                tracing::warn!("stopping the idle built-in Linux runtime: {e}");
                RuntimeStop::Failed(e.to_string())
            }
        }
    }

    #[async_trait]
    impl Runtime for ManagedContainers {
        fn kind(&self) -> BackendKind {
            BackendKind::Container
        }

        async fn ensure_base(
            &self,
            image: &ImageSource,
            base_name: &str,
        ) -> Result<CheckpointInfo> {
            let _busy = self.busy();
            match self.engine().await?.ensure_base(image, base_name).await {
                Err(e) if self.trusts_now(&e).await => {
                    self.engine().await?.ensure_base(image, base_name).await
                }
                done => done,
            }
        }

        async fn start(&self, spec: &StartSpec) -> Result<Instance> {
            self.admit_files("a Linux Space").await?;
            if !spec.mounts.is_empty() {
                self.ready_for_mounts(spec).await?;
            }
            #[cfg(windows)]
            let translated;
            #[cfg(windows)]
            let spec = if spec.mounts.is_empty() {
                spec
            } else {
                translated = self.windows_job_mounts(spec).await?;
                &translated
            };
            let started = {
                let _busy = self.busy();
                match self.engine().await?.start(spec).await {
                    Err(e) if self.trusts_now(&e).await => self.engine().await?.start(spec).await,
                    done => done,
                }
            };
            // A warm-pool member is not a Space in use: once it is up, the
            // idle stop is checked again (a refill must not keep an idle
            // host's VM running).
            if spec.pool_member {
                self.stop_if_idle().await;
            }
            started
        }

        async fn claim(
            &self,
            member: &str,
            new_name: &str,
            identity: &ClaimIdentity,
        ) -> Result<Instance> {
            let _busy = self.busy();
            self.engine().await?.claim(member, new_name, identity).await
        }

        fn keeps_prepared(&self) -> bool {
            true
        }

        async fn save_prepared(&self, name: &str, tag: &str) -> Result<Option<ImageSource>> {
            let _busy = self.busy();
            self.engine().await?.save_prepared(name, tag).await
        }

        async fn find_prepared(&self, tag: &str) -> Result<Option<ImageSource>> {
            let _busy = self.busy();
            self.engine().await?.find_prepared(tag).await
        }

        async fn drop_prepared(&self, tag: &str) -> Result<()> {
            let _busy = self.busy();
            self.engine().await?.drop_prepared(tag).await
        }

        async fn stop(&self, name: &str) -> Result<()> {
            {
                let _busy = self.busy();
                let Some(rt) = self.engine_if_running().await else {
                    return if stopped_names().iter().any(|n| n == name) {
                        Ok(())
                    } else {
                        Err(VmmError::NotFound(name.into()))
                    };
                };
                rt.stop(name).await?;
            }
            // After the operation is done, so its own end does not call
            // the idle stop off.
            self.stop_if_idle().await;
            Ok(())
        }

        async fn suspend(&self, name: &str) -> Result<()> {
            let _busy = self.busy();
            self.engine().await?.suspend(name).await
        }

        async fn resume(&self, name: &str) -> Result<Instance> {
            let _busy = self.busy();
            self.engine().await?.resume(name).await
        }

        async fn fork(&self, source: &str, new_name: &str) -> Result<()> {
            let _busy = self.busy();
            self.engine().await?.fork(source, new_name).await
        }

        async fn fork_apart(&self, source: &str, new_name: &str) -> Result<()> {
            let _busy = self.busy();
            self.engine().await?.fork_apart(source, new_name).await
        }

        async fn checkpoint(&self, name: &str, checkpoint: &str) -> Result<CheckpointInfo> {
            let _busy = self.busy();
            self.engine().await?.checkpoint(name, checkpoint).await
        }

        async fn delete_checkpoint(&self, checkpoint: &str) -> Result<()> {
            let _busy = self.busy();
            self.engine().await?.delete_checkpoint(checkpoint).await
        }

        async fn set_egress(
            &self,
            name: &str,
            policy: &crate::egress::EgressPolicy,
        ) -> Result<crate::egress::Enforcement> {
            let _busy = self.busy();
            self.engine().await?.set_egress(name, policy).await
        }

        async fn set_network(
            &self,
            name: &str,
            settings: &crate::network::NetworkSettings,
        ) -> Result<crate::network::Applied> {
            let _busy = self.busy();
            self.engine().await?.set_network(name, settings).await
        }

        async fn network_events(&self, name: &str) -> Result<Vec<crate::egress::NetworkEvent>> {
            match self.engine_if_running().await {
                Some(rt) => rt.network_events(name).await,
                None => Ok(vec![]),
            }
        }

        async fn egress(&self, name: &str) -> Result<crate::egress::EgressPolicy> {
            Ok(crate::container::egress::kept(name)?
                .map(|k| k.policy)
                .unwrap_or_default())
        }

        async fn list(&self) -> Result<Vec<InstanceSummary>> {
            match self.engine_if_running().await {
                Some(rt) => rt.list().await,
                None => Ok(stopped_names()
                    .into_iter()
                    .map(|name| InstanceSummary {
                        name,
                        backend: BackendKind::Container,
                        status: Status::Stopped,
                    })
                    .collect()),
            }
        }

        async fn status(&self, name: &str) -> Result<Status> {
            match self.engine_if_running().await {
                Some(rt) => rt.status(name).await,
                None if stopped_names().iter().any(|n| n == name) => Ok(Status::Stopped),
                None => Err(VmmError::NotFound(name.into())),
            }
        }

        async fn delete(&self, name: &str) -> Result<()> {
            {
                let _busy = self.busy();
                if !running() && !stopped_names().iter().any(|n| n == name) {
                    return Err(VmmError::NotFound(name.into()));
                }
                self.engine().await?.delete(name).await?;
            }
            self.stop_if_idle().await;
            Ok(())
        }

        async fn delete_if_owned(&self, name: &str, create_id: &str) -> Result<crate::DeleteOwned> {
            let outcome = {
                let _busy = self.busy();
                if !running() && !stopped_names().iter().any(|n| n == name) {
                    return Ok(crate::DeleteOwned::NotFound);
                }
                self.engine()
                    .await?
                    .delete_if_owned(name, create_id)
                    .await?
            };
            if outcome == crate::DeleteOwned::Deleted {
                self.stop_if_idle().await;
            }
            Ok(outcome)
        }

        async fn endpoints(&self, name: &str) -> Result<Endpoints> {
            match self.engine_if_running().await {
                Some(rt) => rt.endpoints(name).await,
                None => Err(VmmError::other(format!(
                    "{name} is stopped (the built-in Linux runtime is not running)"
                ))),
            }
        }

        async fn guest_tcp_listening(&self, name: &str, guest_port: u16) -> Result<Option<bool>> {
            match self.engine_if_running().await {
                Some(rt) => rt.guest_tcp_listening(name, guest_port).await,
                None => Ok(Some(false)),
            }
        }

        async fn guest_exec(&self, name: &str) -> Result<Option<Arc<dyn GuestExec>>> {
            self.engine().await?.guest_exec(name).await
        }
    }

    #[cfg(test)]
    mod idle_tests {
        use super::*;

        #[tokio::test]
        async fn an_operation_in_flight_holds_off_the_idle_stop() {
            use std::sync::atomic::Ordering::SeqCst;
            let m = ManagedContainers::new(crate::container::ContainerConfig::default());
            let before = m.idle.activity.load(SeqCst);
            let guard = m.busy();
            assert_eq!(m.idle.busy.load(SeqCst), 1);
            let during = m.idle.activity.load(SeqCst);
            assert_ne!(before, during);
            drop(guard);
            assert_eq!(m.idle.busy.load(SeqCst), 0);
            // Its end moves the counter again: a stop scheduled while it ran
            // is called off.
            assert_ne!(m.idle.activity.load(SeqCst), during);
        }

        #[tokio::test]
        async fn docker_is_not_restarted_under_another_operation() {
            let m = ManagedContainers::new(crate::container::ContainerConfig::default());
            let _failed = m.busy();
            assert_eq!(m.ca_check(), CaCheck::Again);
            let other = m.busy();
            assert_eq!(m.ca_check(), CaCheck::Never);
            drop(other);
            assert_eq!(m.ca_check(), CaCheck::Again);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_older_windows_runtime_keeps_its_engine() {
        use hyperv::Backend::{Hyperv, Wsl};
        use setup::State::{Complete, Empty, Unfinished, Unmarked};
        let of = |h, w| runtime_of(None, hyperv::Backend::Auto, h, w);
        assert_eq!(of(Empty, Empty), None);
        assert_eq!(of(Unfinished, Unfinished), None);
        assert_eq!(of(Complete(Some(0)), Empty), Some(Hyperv));
        assert_eq!(of(Unfinished, Complete(None)), Some(Wsl));
        assert_eq!(of(Unmarked, Complete(Some(1))), Some(Wsl));
        assert_eq!(of(Unmarked, Empty), Some(Hyperv));
        assert_eq!(of(Empty, Unmarked), Some(Wsl));
        // Both finished: only the setting tells them apart.
        let both = |setting| runtime_of(None, setting, Complete(Some(2)), Complete(Some(3)));
        assert_eq!(both(Wsl), Some(Wsl));
        assert_eq!(both(Hyperv), Some(Hyperv));
        assert_eq!(both(hyperv::Backend::Auto), Some(Hyperv));
        // The setting never names an engine that is not set up.
        assert_eq!(
            runtime_of(None, Wsl, Complete(Some(2)), Unfinished),
            Some(Hyperv)
        );
    }

    #[test]
    fn the_engine_that_was_started_counts_before_the_setting() {
        use hyperv::Backend::{Auto, Hyperv, Wsl};
        use setup::State::{Complete, Empty, Unfinished, Unmarked};
        let done = Complete(Some(3));
        for setting in [Auto, Hyperv, Wsl] {
            assert_eq!(runtime_of(Some(Wsl), setting, done, done), Some(Wsl));
            assert_eq!(runtime_of(Some(Hyperv), setting, done, done), Some(Hyperv));
            assert_eq!(runtime_of(Some(Wsl), setting, done, Unmarked), Some(Wsl));
            // A recorded engine that is gone is not the runtime's.
            assert_eq!(runtime_of(Some(Wsl), setting, done, Empty), Some(Hyperv));
            let gone = runtime_of(Some(Hyperv), setting, Unfinished, done);
            assert_eq!(gone, Some(Wsl));
            assert_eq!(runtime_of(Some(Wsl), setting, Empty, Empty), None);
        }
    }

    #[test]
    fn only_a_named_engine_is_an_active_one() {
        use hyperv::Backend::{Hyperv, Wsl};
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        assert_eq!(active_engine(root), None);
        assert!(!is_superseded(Wsl, root) && !is_superseded(Hyperv, root));
        for unreadable in ["", "auto", "junk"] {
            std::fs::write(engine_file(root), unreadable).unwrap();
            assert_eq!(active_engine(root), None, "{unreadable}");
            assert!(!is_superseded(Wsl, root), "{unreadable}");
        }
        std::fs::write(engine_file(root), "wsl\n").unwrap();
        assert_eq!(active_engine(root), Some(Wsl));
        assert!(!is_superseded(Wsl, root) && is_superseded(Hyperv, root));
    }

    #[cfg(feature = "lume")]
    #[test]
    fn a_check_stands_only_for_the_engine_it_was_made_on() {
        use hyperv::Backend::{Auto, Hyperv, Wsl};
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let now = std::time::Instant::now();
        assert!(!still_verified(None, Auto, root));
        for (engine, other) in [(Wsl, Hyperv), (Hyperv, Wsl)] {
            let verified = Some((now, engine));
            let _ = std::fs::remove_file(engine_file(root));
            for recorded in [false, true] {
                if recorded {
                    std::fs::write(engine_file(root), engine.as_str()).unwrap();
                }
                assert!(still_verified(verified, Auto, root));
                assert!(still_verified(verified, engine, root));
                // The setting changed.
                assert!(!still_verified(verified, other, root));
            }
            // Another process moved the runtime.
            std::fs::write(engine_file(root), other.as_str()).unwrap();
            for setting in [Auto, engine, other] {
                assert!(!still_verified(verified, setting, root), "{setting:?}");
            }
        }
        std::fs::write(engine_file(root), "wsl").unwrap();
        if let Some(old) = now.checked_sub(std::time::Duration::from_secs(30)) {
            assert!(!still_verified(Some((old, Wsl)), Wsl, root));
        }
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn the_old_engine_stops_before_the_new_one_is_active() {
        use hyperv::Backend::{Hyperv, Wsl};
        use setup::State::{Complete, Empty, Unfinished};
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let done = Complete(Some(3));
        let never = || async { panic!("nothing to stop") };
        for other in [Empty, Unfinished] {
            let _ = std::fs::remove_file(engine_file(root));
            assert!(!activate(root, Hyperv, other, never).await.unwrap());
            assert_eq!(active_engine(root), Some(Hyperv));
        }
        // Already on it: a start does not stop anything.
        assert!(!activate(root, Hyperv, done, never).await.unwrap());
        // One that does not stop keeps the runtime.
        let fails = || async { Err(VmmError::other("still running")) };
        assert!(activate(root, Wsl, done, fails).await.is_err());
        assert_eq!(active_engine(root), Some(Hyperv));
        assert_eq!(
            runtime_of(active_engine(root), Wsl, done, done),
            Some(Hyperv)
        );
        let stops = || async {
            assert_eq!(active_engine(root), Some(Hyperv));
            Ok(())
        };
        assert!(activate(root, Wsl, done, stops).await.unwrap());
        assert_eq!(active_engine(root), Some(Wsl));
        assert_eq!(
            runtime_of(active_engine(root), Hyperv, done, done),
            Some(Wsl)
        );
        // An older cua recorded nothing: whichever of the two runs is stopped.
        std::fs::remove_file(engine_file(root)).unwrap();
        let stopped = std::cell::Cell::new(false);
        let stop = || async {
            stopped.set(true);
            Ok(())
        };
        assert!(activate(root, Wsl, done, stop).await.unwrap());
        assert!(stopped.get());
    }

    #[test]
    fn the_vm_size_defaults_to_4_cpus_and_the_memory_ceiling_within_the_host() {
        assert_eq!(clamp_size(None, None, 12, Some(96)), (4, 32));
        assert_eq!(clamp_size(None, None, 2, Some(8)), (2, 4));
        // A spare machine gives the VM most of itself, never all of it.
        assert_eq!(clamp_size(Some(12), Some(80), 12, Some(96)), (12, 80));
        assert_eq!(clamp_size(Some(64), Some(200), 12, Some(96)), (12, 92));
        assert_eq!(clamp_size(Some(0), Some(1), 12, Some(96)), (1, 2));
        assert_eq!(clamp_size(Some(8), Some(16), 8, None), (8, 16));
    }

    #[test]
    fn a_spare_machine_gives_the_vm_most_of_itself_once() {
        assert_eq!(dedicated_size(12, Some(96)), (12, 72));
        assert_eq!(dedicated_size(8, Some(16)), (8, 12));
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, "[default]\non = \"local\"\n").unwrap();
        let wrote = dedicate_to_spaces(&p).unwrap().expect("written");
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("on = \"local\""), "{text}");
        assert_eq!(size_from_config(&p), (Some(wrote.0), Some(wrote.1)));
        // The owner's own choice is kept.
        std::fs::write(&p, "[runtime]\nlinux_memory_gib = 8\n").unwrap();
        assert_eq!(dedicate_to_spaces(&p).unwrap(), None);
        assert_eq!(size_from_config(&p), (None, Some(8)));
    }

    /// The names in `dir`, sorted: a write leaves no temporary file behind.
    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn dedicating_never_replaces_a_config_it_cannot_edit() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        for bytes in [
            // One typo in a file full of settings.
            &b"[default]\non = \"local\"\n\n[relay]\nspaces = tru\n"[..],
            b"[default]\non = \"\xff\"\n",
            b"runtime = \"builtin\"\n",
            b"[[runtime]]\nlinux = \"builtin\"\n",
        ] {
            std::fs::write(&p, bytes).unwrap();
            let e = dedicate_to_spaces(&p).unwrap_err().to_string();
            assert!(e.contains("config.toml"), "{e}");
            assert_eq!(std::fs::read(&p).unwrap(), bytes, "{e}");
        }
        assert_eq!(names_in(dir.path()), ["config.toml"]);
    }

    #[test]
    fn dedicating_keeps_every_other_setting_and_comment() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        for (text, kept) in [
            (
                "# mine\n[default]\non = \"local\" # here\n\n[runtime]\nlinux = \"builtin\"\n",
                &["# mine", "on = \"local\" # here", "linux = \"builtin\""][..],
            ),
            (
                "runtime = { linux = \"builtin\", lume = \"system\" }\n",
                &["linux = \"builtin\"", "lume = \"system\""],
            ),
            ("runtime.linux = \"builtin\"\n", &["linux = \"builtin\""]),
            (
                "[runtime.extra]\nkey = 1\n",
                &["[runtime.extra]", "key = 1"],
            ),
        ] {
            std::fs::write(&p, text).unwrap();
            let (cpus, mem) = dedicate_to_spaces(&p).unwrap().expect("written");
            let after = std::fs::read_to_string(&p).unwrap();
            for k in kept {
                assert!(after.contains(k), "{k} is gone from:\n{after}");
            }
            assert_eq!(size_from_config(&p), (Some(cpus), Some(mem)), "{after}");
        }
        assert_eq!(names_in(dir.path()), ["config.toml"]);
    }

    #[test]
    fn dedicating_keeps_a_size_the_owner_set_even_an_unusable_one() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        for text in [
            "[runtime]\nlinux_cpus = \"many\"\n",
            "[runtime]\nlinux_memory_gib = 0\n",
            "runtime = { linux_cpus = 2 }\n",
        ] {
            std::fs::write(&p, text).unwrap();
            assert_eq!(dedicate_to_spaces(&p).unwrap(), None);
            assert_eq!(std::fs::read_to_string(&p).unwrap(), text);
        }
    }

    #[test]
    fn dedicating_creates_a_missing_config_and_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("home/.cua/config.toml");
        let (cpus, mem) = dedicate_to_spaces(&p).unwrap().expect("written");
        assert_eq!(size_from_config(&p), (Some(cpus), Some(mem)));
        assert_eq!(names_in(p.parent().unwrap()), ["config.toml"]);
    }

    #[test]
    fn a_failed_config_write_changes_nothing_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        // A directory in the way: the rename over it fails.
        let p = dir.path().join("config.toml");
        std::fs::create_dir(&p).unwrap();
        std::fs::write(p.join("inside"), "kept").unwrap();
        assert!(replace_config(&p, b"new").is_err());
        assert_eq!(std::fs::read_to_string(p.join("inside")).unwrap(), "kept");
        assert_eq!(names_in(dir.path()), ["config.toml"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_config_write_replaces_the_file_whole_and_keeps_its_mode() {
        use std::io::Read as _;
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        let old = "[default]\non = \"local\"\n";
        for mode in [0o600, 0o640, 0o644] {
            std::fs::write(&p, old).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
            // A reader that opened the old file still reads all of it: it was
            // replaced, not truncated and rewritten.
            let mut reader = std::fs::File::open(&p).unwrap();
            dedicate_to_spaces(&p).unwrap().expect("written");
            let mut seen = String::new();
            reader.read_to_string(&mut seen).unwrap();
            assert_eq!(seen, old);
            let now = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(now, mode, "{now:o}");
        }
        // Read-only: refused, although a rename could replace it.
        std::fs::write(&p, old).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o400)).unwrap();
        assert!(dedicate_to_spaces(&p).is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), old);
        assert_eq!(names_in(dir.path()), ["config.toml"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_config_is_edited_where_it_points() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let (home, dotfiles) = (dir.path().join("home"), dir.path().join("dotfiles"));
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&dotfiles).unwrap();
        let (link, real) = (home.join("config.toml"), dotfiles.join("cua.toml"));
        symlink("../dotfiles/cua.toml", &link).unwrap();

        // A link to nothing (an unmounted disk) is not an empty config.
        assert!(dedicate_to_spaces(&link).is_err());
        assert!(names_in(&dotfiles).is_empty());

        std::fs::write(&real, "[default]\non = \"local\"\n").unwrap();
        let (cpus, mem) = dedicate_to_spaces(&link).unwrap().expect("written");
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        let text = std::fs::read_to_string(&real).unwrap();
        assert!(text.contains("on = \"local\""), "{text}");
        assert_eq!(size_from_config(&real), (Some(cpus), Some(mem)));
        assert_eq!(names_in(&home), ["config.toml"]);
        assert_eq!(names_in(&dotfiles), ["cua.toml"]);
    }

    #[test]
    fn the_idle_verdict_keeps_the_vm_for_spaces_and_kept_warm_members_only() {
        // Nothing runs: stop.
        assert_eq!(idle_verdict(&[], &[]), IdleVerdict::Stop);
        // A stopped Space does not hold it; a running or paused one does.
        assert_eq!(idle_verdict(&[("a", false)], &[]), IdleVerdict::Stop);
        assert_eq!(
            idle_verdict(&[("a", true), ("b", true), ("c", false)], &[]),
            IdleVerdict::InUse(2)
        );
        // Warm-pool members are not Spaces in use...
        assert_eq!(
            idle_verdict(&[("w1", true)], &[("w1", false, true)]),
            IdleVerdict::Stop
        );
        // ...unless the host keeps their shape warm on purpose.
        assert_eq!(
            idle_verdict(&[("w1", true)], &[("w1", true, true)]),
            IdleVerdict::KeptWarm
        );
        // A kept member that is not running holds nothing up.
        assert_eq!(
            idle_verdict(&[("w1", false)], &[("w1", true, false)]),
            IdleVerdict::Stop
        );
        // A Space next to members still counts.
        assert_eq!(
            idle_verdict(&[("w1", true), ("job", true)], &[("w1", false, true)]),
            IdleVerdict::InUse(1)
        );
    }

    #[test]
    fn the_daemon_stop_says_why_the_runtime_keeps_running() {
        assert_eq!(
            RuntimeStop::KeptForSpaces(2)
                .keeps_running_sentence()
                .unwrap(),
            "the Linux runtime keeps running for 2 Spaces; it stops when they do"
        );
        assert_eq!(
            RuntimeStop::KeptForSpaces(1)
                .keeps_running_sentence()
                .unwrap(),
            "the Linux runtime keeps running for 1 Space; it stops when it does"
        );
        for quiet in [
            RuntimeStop::Stopped,
            RuntimeStop::NotRunning,
            RuntimeStop::Busy,
            RuntimeStop::KeptForSpaces(0),
            RuntimeStop::Failed("x".into()),
        ] {
            assert_eq!(quiet.keeps_running_sentence(), None, "{quiet:?}");
        }
        assert!(
            RuntimeStop::KeptWarm
                .keeps_running_sentence()
                .unwrap()
                .contains("keeps running")
        );
    }

    #[test]
    fn the_inode_limit_defaults_and_never_thrashes() {
        assert_eq!(max_cached_inodes_from(None), DEFAULT_MAX_CACHED_INODES);
        assert_eq!(max_cached_inodes_from(Some(" 50000 ")), 50_000);
        assert_eq!(
            max_cached_inodes_from(Some("junk")),
            DEFAULT_MAX_CACHED_INODES
        );
        assert_eq!(max_cached_inodes_from(Some("5")), 1_000);
    }

    #[test]
    fn the_guest_trimmer_is_a_valid_shell_script_with_its_limits() {
        let setup = vfs_trim_setup(30_000);
        assert!(setup.contains("-gt 30000 "), "{setup}");
        assert!(
            setup.contains(&format!("-gt {TRIM_QUIET_FLOOR} ")),
            "{setup}"
        );
        assert!(setup.contains("echo 2 > /proc/sys/vm/drop_caches"));
        // The script the service runs is the heredoc: it must parse.
        let body = setup
            .split("<<'EOS'\n")
            .nth(1)
            .and_then(|r| r.split("\nEOS\n").next())
            .expect("heredoc");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("trim.sh");
        std::fs::write(&file, body).unwrap();
        let out = match std::process::Command::new("sh")
            .arg("-n")
            .arg(&file)
            .output()
        {
            Ok(o) => o,
            // No `sh` on this PC (a Windows host without Git Bash): nothing to parse it with.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => panic!("{e}"),
        };
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        // The setup itself (the sh -c argument) parses too.
        let setup_file = dir.path().join("setup.sh");
        std::fs::write(&setup_file, &setup).unwrap();
        let out = std::process::Command::new("sh")
            .arg("-n")
            .arg(&setup_file)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn the_shutdown_note_is_read_once() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        record_shutdown_in(d, &RuntimeStop::KeptForSpaces(3));
        assert_eq!(
            take_shutdown_note_in(d).unwrap(),
            "the Linux runtime keeps running for 3 Spaces; it stops when they do"
        );
        assert_eq!(take_shutdown_note_in(d), None);
        // A later stop that stopped everything leaves no stale note.
        record_shutdown_in(d, &RuntimeStop::KeptForSpaces(1));
        record_shutdown_in(d, &RuntimeStop::Stopped);
        assert_eq!(take_shutdown_note_in(d), None);
    }

    #[test]
    fn the_vm_size_reads_the_runtime_table() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(
            &p,
            "[runtime]\nlinux = \"builtin\"\nlinux_cpus = 10\nlinux_memory_gib = 72\n",
        )
        .unwrap();
        assert_eq!(size_from_config(&p), (Some(10), Some(72)));
        std::fs::write(
            &p,
            "[runtime]\nlinux_cpus = \"many\"\nlinux_memory_gib = \"64\"\n",
        )
        .unwrap();
        assert_eq!(size_from_config(&p), (None, Some(64)));
        assert_eq!(
            size_from_config(&dir.path().join("missing.toml")),
            (None, None)
        );
    }

    #[test]
    fn the_setting_parses_and_defaults_to_auto() {
        assert_eq!(LinuxSource::parse("Built-in"), Some(LinuxSource::Builtin));
        assert_eq!(LinuxSource::parse("system"), Some(LinuxSource::System));
        assert_eq!(LinuxSource::parse("docker"), None);
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("config.toml");
        assert_eq!(LinuxSource::from_config(&p), LinuxSource::Auto);
        std::fs::write(&p, "[runtime]\nlume = \"system\"\nlinux = \"builtin\"\n").unwrap();
        assert_eq!(LinuxSource::from_config(&p), LinuxSource::Builtin);
        assert!(!LinuxSource::System.allows_builtin());
        assert_eq!(
            LinuxSource::Auto.allows_builtin(),
            cfg!(any(target_os = "macos", windows))
        );
    }

    /// The pins here and the image's versions.env name the same releases
    /// (the image is built from the file; the SDK downloads by these).
    #[test]
    fn the_pins_match_the_image_build() {
        let env = include_str!("../../../../images/runtime-gvisor/versions.env");
        let get = |k: &str| {
            env.lines()
                .find_map(|l| l.strip_prefix(&format!("{k}=")))
                .unwrap_or_else(|| panic!("{k} in versions.env"))
                .to_string()
        };
        assert_eq!(get("COLIMA_VERSION"), COLIMA_VERSION);
        assert_eq!(get("LIMA_VERSION"), LIMA_VERSION);
        assert_eq!(get("GVISOR_VERSION"), GVISOR_VERSION);
        assert!(DISK_TAG.starts_with(&get("RUNTIME_VERSION")));
        for p in [colima_pin(), lima_pin(), disk_pin()] {
            assert_eq!(p.sha256.len(), 64);
            assert!(p.size > 1 << 20);
        }
        assert!(colima_pin().url.contains(&format!("v{COLIMA_VERSION}/")));
        assert!(
            lima_pin()
                .url
                .contains(&format!("v{LIMA_VERSION}/lima-{LIMA_VERSION}-Darwin"))
        );
        // A few hundred MB in all.
        assert!(first_use_download() < 600 << 20);
    }

    #[test]
    fn the_profile_runs_gvisor_by_default_and_shares_nothing() {
        let y = profile_yaml("aarch64", 4, 4);
        assert!(y.contains("default-runtime: runsc"));
        assert!(y.contains("path: /usr/local/bin/runsc"));
        // The runsc wrapper of memory checkpoints is registered too.
        assert!(y.contains(
            "    cua-runsc:\n      path: /usr/local/lib/cua/cua-runsc\n      runtimeArgs:\n        \
             - --allow-suid\n"
        ));
        // Setuid (`sudo`, `fusermount3`) works for the Space user (#4667).
        assert!(
            y.contains("      runtimeArgs:\n        - --allow-suid\n"),
            "{y}"
        );
        // A container Space's files survive stop and start: its root is on the
        // engine's disk (the wrapper above keeps gVisor's overlay, which its
        // memory checkpoints store).
        assert!(y.contains(
            "    runsc:\n      path: /usr/local/bin/runsc\n      runtimeArgs:\n        - --allow-suid\n        \
             - --overlay2=none\n        - --host-uds=create\n    cua-runsc:"
        ), "{y}");
        assert!(y.contains("vmType: vz"));
        assert!(y.contains("autoActivate: false"));
        assert!(y.contains("forceDiskImage: true"));
        // No `mounts:` key: Colima then mounts nothing (an empty list would
        // mount the home directory).
        assert!(!y.contains("mounts"));
    }

    /// By default the VM boots at 75% of the Mac, at most 32 GiB, at least
    /// 4 GiB: the host backs it only as the guest touches it.
    #[test]
    fn the_vm_boots_at_three_quarters_of_the_mac_up_to_32_gib() {
        assert_eq!(ceiling_gib(Some(8)), 6);
        assert_eq!(ceiling_gib(Some(16)), 12);
        assert_eq!(ceiling_gib(Some(32)), 24);
        assert_eq!(ceiling_gib(Some(96)), MAX_GIB);
        assert_eq!(ceiling_gib(Some(192)), MAX_GIB);
        assert_eq!(ceiling_gib(Some(4)), MIN_GIB);
        assert_eq!(ceiling_gib(None), MIN_GIB);
        // No setting: the ceiling, within the host's reserve.
        assert_eq!(clamp_size(None, None, 8, Some(16)), (4, 12));
        // A setting wins.
        assert_eq!(clamp_size(None, Some(6), 8, Some(16)), (4, 6));
    }

    #[test]
    fn the_profile_shares_only_the_directories_it_is_given() {
        let share = |path: &str, writable| Share {
            path: path.into(),
            writable,
        };
        let shares = vec![
            share("/home/ada/.cua/jobs", true),
            share("/home/ada/My Cua/job-data", true),
            share("/home/ada/.cua/repo-cache", false),
        ];
        let y = profile_yaml_sharing("aarch64", 4, 4, &shares);
        assert!(y.contains("mountType: virtiofs\nmounts:\n"), "{y}");
        assert!(
            y.contains("  - location: \"/home/ada/.cua/jobs\"\n    writable: true\n"),
            "{y}"
        );
        assert!(
            y.contains("  - location: \"/home/ada/My Cua/job-data\"\n    writable: true\n"),
            "{y}"
        );
        assert!(
            y.contains("  - location: \"/home/ada/.cua/repo-cache\"\n    writable: false\n"),
            "{y}"
        );
        assert_eq!(y.matches("location:").count(), 3);
        // Everything else is the same profile.
        assert!(y.starts_with(&profile_yaml("aarch64", 4, 4)));
        assert!(is_shared(&host::cua_home().join("jobs/cj-1-1/job")));
        assert!(!is_shared(&host::cua_home().join("host")));
    }

    #[test]
    fn the_repo_cache_is_shared_read_only_and_apart_from_what_jobs_write() {
        let shares = shares();
        let (writable, read_only): (Vec<&Share>, Vec<&Share>) =
            shares.iter().partition(|s| s.writable);
        assert_eq!(writable.len(), JOB_SHARES.len());
        let [cache] = read_only.as_slice() else {
            panic!("{read_only:?}");
        };
        assert_eq!(cache.path, host::cua_home().join(REPO_CACHE_SHARE));
        for w in writable {
            assert!(!w.path.starts_with(&cache.path) && !cache.path.starts_with(&w.path));
        }
        let mount = |host: PathBuf, read_only| crate::Mount {
            host,
            guest: "/x".into(),
            read_only,
        };
        assert!(check_shared(&mount(cache.path.clone(), true)).is_ok());
        for inside in [cache.path.clone(), cache.path.join("m")] {
            let e = check_shared(&mount(inside, false)).unwrap_err().to_string();
            assert!(e.contains("mounted read-only"), "{e}");
        }
        assert!(check_shared(&mount(host::cua_home().join("job-cache/uv"), false)).is_ok());
        assert!(check_shared(&mount(host::cua_home(), true)).is_err());
    }

    #[test]
    fn boot_progress_follows_colima_s_log() {
        assert_eq!(
            boot_fraction(r#"level=info msg="[hostagent] Starting VZ (hint: ...)""#),
            Some(0.3)
        );
        assert_eq!(boot_fraction(r#"level=info msg=done"#), Some(1.0));
        assert_eq!(boot_fraction("unrelated"), None);
        assert_eq!(
            last_error("a\ntime=x level=fatal msg=\"error starting vm: boom\"\n"),
            "error starting vm: boom"
        );
    }

    #[test]
    fn its_socket_is_recognised_and_not_a_user_engine() {
        let ep = endpoint();
        assert!(is_endpoint(&ep));
        assert!(!is_endpoint("unix:///Users/me/.colima/default/docker.sock"));
        // engine::classify must not mistake it for the user's Colima.
        #[cfg(feature = "container")]
        assert!(!matches!(
            crate::container::engine::classify(&ep),
            crate::container::engine::EngineKind::Colima { .. }
        ));
    }

    #[tokio::test]
    async fn a_boot_in_progress_is_waited_for_though_the_engine_answers() {
        use futures::FutureExt as _;
        let setup = tokio::sync::Mutex::new(());
        // Up, and nobody is setting it up: no lock is kept.
        assert!(settled(&setup, || true).await.is_none());
        assert!(setup.try_lock().is_ok());
        // The first caller is still booting it.
        let boot = setup.lock().await;
        let mut second = std::pin::pin!(settled(&setup, || true));
        assert!(second.as_mut().now_or_never().is_none());
        drop(boot);
        let held = second.await;
        assert!(held.is_some() && setup.try_lock().is_err());
        drop(held);
        // Down: this caller sets it up, holding the lock.
        assert!(settled(&setup, || false).await.is_some());
    }

    #[test]
    fn the_guest_scripts_answers_are_told_apart() {
        assert_eq!(ca_sync_answer("unchanged\n").unwrap(), CaSync::Unchanged);
        assert_eq!(ca_sync_answer("restarted\n").unwrap(), CaSync::Restarted);
        assert_eq!(ca_sync_answer("deferred\n").unwrap(), CaSync::Deferred);
        assert!(ca_sync_answer("").is_err());
        assert!(ca_sync_answer("restarted\nmore").is_err());
    }

    /// The VM's own trust store accepts a server certificate signed by a CA
    /// the host trusts, and refuses it again once the host drops the CA.
    #[cfg(all(feature = "container", feature = "lume", target_os = "macos"))]
    async fn host_cas_reach_the_vm() {
        let tools = installed_tools().unwrap();
        let (cas, leaf) = ca::tests::sample();
        let verify = async || {
            let args = ["ssh", "--", "openssl", "verify"];
            run_colima_with(&tools, &args, leaf.as_bytes(), 60).await
        };
        assert!(verify().await.is_err());
        let sync =
            async |cas: &ca::HostCas, check| sync_host_cas(&tools, cas, check).await.unwrap();
        // Not while something else uses the engine.
        assert_eq!(sync(&cas, CaCheck::Never).await, CaSync::Deferred);
        assert!(verify().await.is_err());
        assert_eq!(sync(&cas, CaCheck::IfChanged).await, CaSync::Restarted);
        wait_engine().await.unwrap();
        verify().await.unwrap();
        // Asked again, the VM has nothing to do.
        assert_eq!(sync(&cas, CaCheck::Again).await, CaSync::Unchanged);
        let none = ca::HostCas::default();
        assert_eq!(sync(&none, CaCheck::IfChanged).await, CaSync::Restarted);
        wait_engine().await.unwrap();
        assert!(verify().await.is_err());
    }

    /// Opt-in (network, boots a VM, about 480 MB): sets up the built-in
    /// runtime in a temporary `CUA_HOME`, runs a container under runsc,
    /// stops and removes it.
    /// `CUA_HOME=<tmp> CUA_RUNTIME_LINUX=builtin cargo test -p cua-vmm --lib managed -- --ignored`
    #[cfg(all(feature = "container", feature = "lume", target_os = "macos"))]
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "downloads and boots the built-in Linux runtime (network, a VM)"]
    async fn sets_up_boots_and_removes_the_builtin_runtime() {
        let home = std::env::var("CUA_HOME").expect("set CUA_HOME to a temporary directory");
        assert!(
            !home.is_empty() && !home.ends_with("/.cua"),
            "never the real cua home"
        );
        let uri = ensure().await.unwrap();
        assert!(running());
        let rt = crate::container::ContainerRuntime::connect(crate::container::ContainerConfig {
            endpoint: Some(uri),
            ..Default::default()
        })
        .await
        .unwrap();
        assert!(rt.runtimes().await.unwrap().iter().any(|r| r == "runsc"));
        let info = rt.docker().info().await.unwrap();
        assert_eq!(info.default_runtime.as_deref(), Some("runsc"));
        host_cas_reach_the_vm().await;
        stop(&[]).await.unwrap();
        assert!(!running());
        remove().await.unwrap();
        assert!(!root().exists());
    }
}
