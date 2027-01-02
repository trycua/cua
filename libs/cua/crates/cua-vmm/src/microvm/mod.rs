//! microVM backend: Firecracker on Linux/KVM, Virtualization.framework on
//! macOS ([`vz`]), booting OCI rootfs images. What follows describes the
//! Linux host; [`vz`] says how a Mac differs.
//!
//! Each Space is one `firecracker` process inside its own user + network
//! namespace created by `pasta` (passt): unprivileged, with NAT egress and
//! guest ports forwarded to host loopback. Every VM sees the same guest
//! address, so a snapshot restores into any namespace.
//!
//! Disks: the image's rootfs is one read-only ext4 per image digest,
//! attached over virtio-pmem and mounted with DAX, so every VM of that
//! image reads the host's page cache (a browser binary is in memory once
//! per host, not once per VM); `CUA_MICROVM_BASE=squashfs` uses a
//! compressed squashfs block device instead. A writable overlay over it
//! has the VM's own sparse ext4 scratch disk as its upper layer. The init
//! (`cua-microvm-init`, from a tiny initramfs) sets that up and runs the
//! image's ENTRYPOINT/CMD with its environment, as a container would.
//!
//! Snapshots: `checkpoint` pauses the VM, writes its memory and device
//! state (to tmpfs, then moved to disk) and copies its scratch disk, and
//! resumes it. `fork` makes a new VM that restores from such a snapshot
//! (or a copy of a stopped VM's disk); forks of one snapshot map its memory
//! file privately, sharing its pages.
//!
//! Warm starts: the first boot of a configuration with a readiness probe
//! (image, CPUs, memory, command, environment) is snapshotted once its
//! probes pass, before it gets an identity. Later starts of the same
//! configuration restore that snapshot and then receive their own identity
//! over vsock (Spaces token, hostname, entropy, clock), which is how a
//! Space comes up in a fraction of its boot time. `CUA_MICROVM_WARM=0`
//! turns this off. The snapshot is taken once the guest's CPUs have gone
//! quiet, so restored VMs do not finish the desktop's start-up themselves.
//!
//! Warm pools: a pool member ([`StartSpec::pool_member`]) is restored from
//! the golden snapshot like a warm start and then paused: it costs no CPU
//! and little memory (the snapshot's pages are shared through the page
//! cache). [`Runtime::claim`] renames it (its directory moves with the
//! running VMM), resumes it and sends its identity over vsock. Every
//! restore, fork and claim gets a new token (or none), hostname, machine
//! id, clock and entropy; the guest address is the same in every VM, each
//! in its own network namespace, so there is no lease to renew.
//!
//! Layout under `~/.cua/vmm/microvm`: `bases/<digest>/rootfs{-v2.ext4,.sqfs}`,
//! `kernel/`, `initrd/<init-hash>.cpio`, `templates/scratch-<n>g.ext4`,
//! `golden/<key>/`, `checkpoints/<name>/` and `instances/<name>/`.
// Off Linux/macOS only the parts the rest of cua names are used.
#![cfg_attr(not(unix), allow(dead_code))]

pub mod agent;
pub mod assets;
pub mod console;
mod ext4;
pub mod fcapi;
mod layers;
mod publish;
pub mod qmp;
pub mod rootfs;
pub mod vz;
pub mod whpx;

/// Firecracker runs on Linux only; the rest of cua builds this module on
/// every OS (the daemon names the runtime everywhere), so the few calls into
/// unix-only APIs fail with this on other systems.
#[cfg(not(unix))]
pub(crate) fn unix_only(what: &str) -> VmmError {
    VmmError::other(format!("{what}: Firecracker microVMs run on Linux only"))
}

/// A unix socket stream (the Firecracker API and the guest's vsock).
#[cfg(unix)]
pub(crate) type UnixSock = tokio::net::UnixStream;
#[cfg(not(unix))]
pub(crate) type UnixSock = tokio::io::DuplexStream;

/// Connects to the unix socket at `path`.
pub(crate) async fn connect_unix(path: &Path) -> std::io::Result<UnixSock> {
    #[cfg(unix)]
    {
        tokio::net::UnixStream::connect(path).await
    }
    #[cfg(not(unix))]
    {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!(
                "{}: unix sockets (Firecracker microVMs run on Linux only)",
                path.display()
            ),
        ))
    }
}

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use cua_microvm_init::{BootConfig, Identity, Request};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::error::{Result, VmmError};
use crate::exec::GuestExec;
use crate::host;
use crate::process::{self, Found, Liveness, ProcId, Signal};
use crate::runtime::{RootfsResolver, Runtime};
use crate::types::*;

pub use agent::{Agent, VsockExec};
pub use assets::MicroVmReport;
pub use fcapi::FcApi;
pub use vz::VzApi;

use publish::{Marker, Staged, blocking};

/// The monitor a microVM runs in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Vmm {
    /// Firecracker (Linux/KVM).
    Firecracker,
    /// `cua-vz`, Virtualization.framework (macOS on Apple silicon).
    Vz,
    /// QEMU on the Windows Hypervisor Platform ([`whpx`]).
    Qemu,
}

impl Vmm {
    /// This host's.
    pub fn host() -> Self {
        if cfg!(target_os = "macos") {
            Vmm::Vz
        } else if cfg!(windows) {
            Vmm::Qemu
        } else {
            Vmm::Firecracker
        }
    }

    /// The backend its VMs are listed under (a Windows microVM is the Linux
    /// microVM backend's id, `firecracker`: its monitor is QEMU).
    pub fn backend(self) -> BackendKind {
        match self {
            Vmm::Firecracker | Vmm::Qemu => BackendKind::Firecracker,
            Vmm::Vz => BackendKind::Vz,
        }
    }

    fn accel(self) -> &'static str {
        match self {
            Vmm::Firecracker => "kvm",
            Vmm::Vz => "vz",
            Vmm::Qemu => "whpx",
        }
    }
}

/// A VM's monitor control: Firecracker's API, `cua-vz`'s, or none (QEMU
/// has no snapshots here, so nothing to pause for).
enum Ctl {
    Fc(FcApi),
    Vz(VzApi),
    /// QEMU: its QMP socket (`stop` and `cont` pause and resume the CPUs).
    Qemu(PathBuf),
}

impl Ctl {
    async fn pause(&self) -> Result<()> {
        match self {
            Ctl::Fc(a) => a.pause().await,
            Ctl::Vz(a) => a.pause().await,
            Ctl::Qemu(p) => qmp::command(p, "stop", json!({}), Duration::from_secs(20))
                .await
                .map(drop),
        }
    }

    async fn resume(&self) -> Result<()> {
        match self {
            Ctl::Fc(a) => a.resume().await,
            Ctl::Vz(a) => a.resume().await,
            Ctl::Qemu(p) => qmp::command(p, "cont", json!({}), Duration::from_secs(20))
                .await
                .map(drop),
        }
    }
}

/// A VM's lock, for as long as anything holds it.
type Owner = Arc<tokio::sync::OwnedMutexGuard<()>>;

/// Resumes a VM that a snapshot paused, when the snapshot fails to or is
/// dropped half way: the VM's state says it is running, so no later start
/// would. Holds the VM's lock (when its caller gave it) until that is done.
struct ResumeGuard(Option<(Ctl, Option<Owner>)>);

impl ResumeGuard {
    /// Pauses the VM `ctl` controls until [`Self::resume`], or the drop.
    async fn pause(ctl: Ctl, owner: Option<Owner>) -> Result<Self> {
        // Armed first: a request given up on may still be carried out.
        let guard = Self(Some((ctl, owner)));
        if let Some((ctl, _)) = &guard.0 {
            ctl.pause().await?;
        }
        Ok(guard)
    }

    async fn resume(mut self) -> Result<()> {
        if let Some((ctl, _)) = &self.0 {
            ctl.resume().await?;
        }
        self.0 = None;
        Ok(())
    }
}

impl Drop for ResumeGuard {
    fn drop(&mut self) {
        if let Some((ctl, owner)) = self.0.take() {
            crate::cleanup::spawn(async move {
                let _owner = owner;
                let mut last = None;
                for _ in 0..5 {
                    match ctl.resume().await {
                        Ok(()) => return,
                        Err(e) => last = Some(e),
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                tracing::warn!(error = ?last, "a microVM may still be paused after an interrupted snapshot");
            });
        }
    }
}

/// The directory of a VM being made: removed when dropped before
/// [`Self::keep`].
struct NewDir(Option<PathBuf>);

impl NewDir {
    /// Makes `dir`, which nothing else may have made.
    fn create(dir: &Path, name: &str) -> Result<Self> {
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match std::fs::create_dir(dir) {
            Ok(()) => Ok(Self(Some(dir.to_path_buf()))),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(VmmError::AlreadyExists(name.into()))
            }
            Err(e) => Err(e.into()),
        }
    }

    fn keep(mut self) {
        self.0 = None;
    }
}

impl Drop for NewDir {
    fn drop(&mut self) {
        if let Some(d) = self.0.take() {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

/// What a QEMU microVM (Windows) does not do: save memory. QEMU's WHPX
/// accelerator blocks migration ("missing dirty memory tracking support"), so
/// there is no snapshot of a running VM's memory, and so no warm start, warm
/// pool or memory fork; a checkpoint is the disk, and a fork boots from it.
fn qemu_unsupported(op: &'static str) -> VmmError {
    VmmError::Unsupported {
        backend: "microvm (QEMU on Windows)",
        op,
    }
}

/// Environment variables that carry the Spaces token; the token goes to the
/// guest's token file instead of the environment.
const TOKEN_VARS: [&str; 3] = ["CUA_SPACESD_TOKEN", "CUA_ENV_TOKEN", "CUA_GUESTD_TOKEN"];

/// Default size of a VM's (sparse) scratch disk.
const DEFAULT_DISK_GB: u32 = 16;

/// A guest counts as settled when its CPUs are busy less than this share
/// of the time...
const QUIET_BUSY: f64 = 0.05;
/// ...over two consecutive windows this long.
const QUIET_WINDOW: Duration = Duration::from_millis(150);

/// `(busy, total)` jiffies from the `cpu` line of `/proc/stat`.
fn cpu_jiffies(stat: &str) -> Option<(u64, u64)> {
    let line = stat.lines().find(|l| l.starts_with("cpu "))?;
    let v: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|x| x.parse().ok())
        .collect();
    if v.len() < 4 {
        return None;
    }
    // user nice system idle iowait irq softirq steal ...: idle and iowait
    // are not busy; guest time is already counted in user.
    // The guest wrote these numbers: any of them may be nonsense.
    let total = v.iter().take(8).try_fold(0u64, |t, x| t.checked_add(*x))?;
    let idle = v[3].checked_add(v.get(4).copied().unwrap_or(0))?;
    Some((total - idle, total))
}

/// Whether the CPUs were nearly idle between two [`cpu_jiffies`]. Counters
/// that run backwards say nothing.
fn is_quiet(last: (u64, u64), now: (u64, u64)) -> bool {
    match (now.0.checked_sub(last.0), now.1.checked_sub(last.1)) {
        (Some(busy), Some(total)) => total > 0 && (busy as f64) < QUIET_BUSY * total as f64,
        _ => false,
    }
}

/// Golden snapshots kept (oldest removed first).
const MAX_GOLDEN: usize = 8;

/// Configuration for [`MicroVmRuntime`].
#[derive(Clone)]
pub struct MicroVmConfig {
    /// State root (default `~/.cua/vmm/microvm`).
    pub root: PathBuf,
    /// Pulls OCI images' layers (implemented by `cua-image`).
    pub resolver: Option<Arc<dyn RootfsResolver>>,
    /// Snapshot the first boot of a configuration and restore later starts
    /// from it (`CUA_MICROVM_WARM=0` turns it off).
    pub warm: bool,
    /// Where snapshots are written before they move to disk (default a
    /// directory in `/dev/shm`, when it has room).
    pub stage: Option<PathBuf>,
    /// How long `stop` waits for the guest to power off.
    pub graceful_stop: Duration,
    /// How new VMs attach their image (squashfs under `cua-vz`, which has
    /// no virtio-pmem).
    pub base_format: BaseFormat,
    /// The monitor ([`Vmm::host`] by default).
    pub vmm: Vmm,
}

impl Default for MicroVmConfig {
    fn default() -> Self {
        let vmm = Vmm::host();
        Self {
            root: host::cua_home().join("vmm").join("microvm"),
            resolver: None,
            warm: std::env::var("CUA_MICROVM_WARM").map_or(true, |v| v != "0"),
            stage: None,
            graceful_stop: Duration::from_secs(10),
            base_format: match vmm {
                Vmm::Vz | Vmm::Qemu => BaseFormat::Squashfs,
                Vmm::Firecracker => BaseFormat::from_env(),
            },
            vmm,
        }
    }
}

/// What a state entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    Instance,
    /// A fork source created by `ensure_base` (a rootfs, no disk).
    Base,
}

/// Persisted per-VM state (`instances/<name>/state.json`, 0600: it holds
/// the Spaces token).
#[derive(Clone, Serialize, Deserialize)]
pub struct VmState {
    pub name: String,
    pub kind: EntryKind,
    pub image: String,
    /// The rootfs (`bases/<base>/`, see [`BaseFormat`]).
    pub base: String,
    #[serde(default)]
    pub base_format: BaseFormat,
    pub cpus: u32,
    pub memory_mb: u64,
    pub disk_gb: u32,
    /// Guest ports to publish.
    #[serde(default)]
    pub ports: Vec<u16>,
    /// Guest → host ports of the current run.
    #[serde(default)]
    pub host_ports: BTreeMap<u16, u16>,
    /// The workload (without identity).
    pub boot: BootConfig,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub probes: Vec<Probe>,
    #[serde(default)]
    pub restrict_network: bool,
    /// The egress policy ([`crate::egress`]; `None`: never set), enforced in
    /// the VM's network namespace from its first instruction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress: Option<crate::egress::EgressPolicy>,
    /// Its network settings ([`crate::network`]); `None`: kept from before
    /// them (its policy is migrated at boot).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<crate::network::NetworkSettings>,
    /// The network's process: `pasta` (Linux) or the network gateway
    /// (macOS, [`crate::netgw`]).
    #[serde(default)]
    pub pasta_pid: Option<u32>,
    /// Which process `pasta_pid` is, for the network gateway (`pasta` has a
    /// record of its own, [`crate::pasta::record_pid`]). `None` in a state an
    /// older cua wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_process_id: Option<ProcId>,
    /// The monitor's process: `firecracker`, `cua-vz` or QEMU. Only to be
    /// trusted through [`VmState::process`].
    #[serde(default)]
    pub fc_pid: Option<u32>,
    /// Which process `fc_pid` is; `None` in a state an older cua wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fc_process_id: Option<ProcId>,
    /// `cua-vz`'s socket directory (`<root>/run/<id>`: short, as a Unix
    /// socket path must be), for the run in progress.
    #[serde(default)]
    pub sock_id: Option<String>,
    #[serde(default)]
    pub paused: bool,
    /// QEMU (Windows): the loopback port the init's TCP link is forwarded
    /// to, and the key its connections start with, for the run in progress.
    #[serde(default)]
    pub agent_port: Option<u16>,
    #[serde(default)]
    pub agent_key: Option<String>,
    /// QEMU (Windows): the VM's QMP socket (`unix:`), under its run directory.
    #[serde(default)]
    pub qmp_sock: Option<PathBuf>,
    /// A snapshot directory the next start restores (a fork).
    #[serde(default)]
    pub restore_from: Option<PathBuf>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// `cold`, `warm` (a golden snapshot) or `restore` (a fork).
    #[serde(default)]
    pub last_start: Option<String>,
    pub created_at: u64,
    /// A warm-pool member: running (paused) with no identity of its own
    /// until [`Runtime::claim`] binds it to a Space.
    #[serde(default)]
    pub pool_member: bool,
    /// A memory file that holds exactly this running VM's memory as of
    /// its last load or snapshot (it was restored with dirty-page tracking):
    /// its next snapshot writes only the pages changed since, on top of a
    /// copy of this file.
    #[serde(default)]
    pub mem_base: Option<MemBase>,
    /// A warm standby (QEMU): a VM booted from this checkpoint's disk and kept
    /// paused, so a fork of the checkpoint skips the boot. Hidden from lists;
    /// the next fork of the checkpoint takes it.
    #[serde(default)]
    pub standby_of: Option<String>,
    /// The standby finished booting and is paused (only then can it be taken).
    #[serde(default)]
    pub standby_ready: bool,
}

impl std::fmt::Debug for VmState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VmState")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("image", &self.image)
            .field("base", &self.base)
            .field("base_format", &self.base_format)
            .field("cpus", &self.cpus)
            .field("memory_mb", &self.memory_mb)
            .field("disk_gb", &self.disk_gb)
            .field("ports", &self.ports)
            .field("host_ports", &self.host_ports)
            .field("boot", &self.boot)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("probes", &self.probes)
            .field("restrict_network", &self.restrict_network)
            .field("egress", &self.egress)
            .field("network", &self.network)
            .field("pasta_pid", &self.pasta_pid)
            .field("net_process_id", &self.net_process_id)
            .field("fc_pid", &self.fc_pid)
            .field("fc_process_id", &self.fc_process_id)
            .field("sock_id", &self.sock_id)
            .field("paused", &self.paused)
            .field("agent_port", &self.agent_port)
            .field("agent_key", &self.agent_key.as_ref().map(|_| "<redacted>"))
            .field("qmp_sock", &self.qmp_sock)
            .field("restore_from", &self.restore_from)
            .field("source", &self.source)
            .field("labels", &self.labels)
            .field("last_start", &self.last_start)
            .field("created_at", &self.created_at)
            .field("pool_member", &self.pool_member)
            .field("mem_base", &self.mem_base)
            .field("standby_of", &self.standby_of)
            .field("standby_ready", &self.standby_ready)
            .finish()
    }
}

impl VmState {
    /// The monitor's process, for the VM in directory `dir`.
    pub fn process(&self, dir: &Path) -> Found {
        process::find(self.fc_pid, self.fc_process_id.as_ref(), |pid| {
            if let Some(sock) = &self.qmp_sock {
                // QEMU: its control socket is this run's.
                let sock = sock.to_string_lossy();
                let argv = process::argv(pid)?;
                return Some(
                    process::runs(&argv, "qemu-") && argv.iter().any(|a| a.contains(sock.as_ref())),
                );
            }
            // Firecracker and cua-vz run in the VM's directory. What else
            // runs there is not known to be the monitor, nor not to be.
            if !in_dir(pid, dir)? {
                return Some(false);
            }
            let argv = process::argv(pid)?;
            (process::runs(&argv, "firecracker") || process::runs(&argv, "cua-vz")).then_some(true)
        })
    }

    /// The network gateway's process ([`Vmm::Vz`]), for the VM in directory
    /// `dir`.
    fn net_process(&self, dir: &Path) -> Found {
        process::find(self.pasta_pid, self.net_process_id.as_ref(), |pid| {
            Some(in_dir(pid, dir)? && crate::netgw::is_gateway(&vz::pid_path(pid)?))
        })
    }

    fn set_process(&mut self, id: Option<ProcId>) {
        self.fc_pid = id.as_ref().map(|p| p.pid);
        self.fc_process_id = id;
    }

    fn set_net_process(&mut self, id: Option<ProcId>) {
        self.pasta_pid = id.as_ref().map(|p| p.pid);
        self.net_process_id = id;
    }
}

/// Whether process `pid` runs in directory `dir` (`None`: not readable).
fn in_dir(pid: u32, dir: &Path) -> Option<bool> {
    let cwd = vz::pid_cwd(pid)?;
    Some(cwd == dir || std::fs::canonicalize(dir).is_ok_and(|d| d == cwd))
}

/// The first child of process `pid`: pasta's command (Linux).
#[cfg(unix)]
fn first_child(pid: u32) -> Option<ProcId> {
    let read = || {
        std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
            .ok()
            .and_then(|s| s.split_whitespace().next()?.parse::<u32>().ok())
    };
    let child = ProcId::of(read()?)?;
    // Still its child: the identity is that child's.
    (read() == Some(child.pid)).then_some(child)
}

/// A memory file, and the inode it had, so a file replaced or deleted
/// since is never mistaken for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemBase {
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
}

impl MemBase {
    fn of(path: &Path) -> Option<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let m = std::fs::metadata(path).ok()?;
            Some(Self {
                path: path.to_path_buf(),
                dev: m.dev(),
                ino: m.ino(),
            })
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            None
        }
    }

    /// Whether the file is still the one recorded.
    fn intact(&self) -> bool {
        Self::of(&self.path).is_some_and(|now| now == *self)
    }
}

/// `meta.json` of a snapshot directory (a checkpoint, a golden snapshot or
/// a fork's own snapshot).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SnapshotMeta {
    pub name: String,
    #[serde(default)]
    pub source: Option<String>,
    pub image: String,
    pub base: String,
    #[serde(default)]
    pub base_format: BaseFormat,
    pub cpus: u32,
    pub memory_mb: u64,
    pub disk_gb: u32,
    #[serde(default)]
    pub ports: Vec<u16>,
    pub boot: BootConfig,
    #[serde(default)]
    pub probes: Vec<Probe>,
    #[serde(default)]
    pub restrict_network: bool,
    /// The source's egress policy: forks inherit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress: Option<crate::egress::EgressPolicy>,
    /// The source's network settings: forks inherit them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<crate::network::NetworkSettings>,
    /// Memory and device state were saved (else only the disk: a fork
    /// boots it cold).
    pub memory: bool,
    pub created_at: u64,
    /// A fork source to keep: [`Runtime::delete_checkpoint`] refuses it
    /// until it is unpinned ([`MicroVmRuntime::pin_checkpoint`]).
    #[serde(default)]
    pub pinned: bool,
}

/// Image config the workload comes from.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct BaseMeta {
    reference: String,
    run: crate::runtime::OciRunConfig,
    /// Digest-pinned references known to name this rootfs.
    #[serde(default)]
    pinned: Vec<String>,
    /// Content id of the static cua-spacesd built into this rootfs
    /// ([`crate::inject`]); `None` for the image as it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    spacesd: Option<String>,
}

/// The microVM (Firecracker) backend.
pub struct MicroVmRuntime {
    cfg: MicroVmConfig,
    locks: std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Host ports recently handed to VMs (see [`MicroVmRuntime::pick_ports`]).
    recent_ports: std::sync::Mutex<HashMap<u16, std::time::Instant>>,
    /// vCPUs of boots in progress (counted against [`vcpu_limit`]).
    booting_vcpus: std::sync::atomic::AtomicU32,
}

/// The most microVM vCPUs this host runs at once: `CUA_MICROVM_MAX_VCPUS`,
/// else 256 inside a VM (nested KVM on an AWS c8i host runs at most 256
/// nested vCPUs at once: the 257th fails with KVM_EXIT_FAIL_ENTRY, and
/// with 2-vCPU guests running ones went down too), else no limit.
pub fn vcpu_limit() -> u32 {
    if let Some(n) = std::env::var("CUA_MICROVM_MAX_VCPUS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
    {
        return n;
    }
    let nested = std::fs::read_to_string("/proc/cpuinfo")
        .map(|c| {
            c.lines()
                .any(|l| l.starts_with("flags") && l.split_whitespace().any(|f| f == "hypervisor"))
        })
        .unwrap_or(false);
    if nested { 256 } else { u32::MAX }
}

/// Releases a boot's vCPU reservation.
struct VcpuReservation<'a>(&'a std::sync::atomic::AtomicU32, u32);

impl Drop for VcpuReservation<'_> {
    fn drop(&mut self) {
        self.0
            .fetch_sub(self.1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Tears down a `pasta` helper (and any verified child) when a Firecracker
/// launch fails or is cancelled before its state is persisted.
#[cfg(unix)]
struct PastaGuard {
    pasta: Option<(u32, Option<u64>)>,
    dir: PathBuf,
    tree_key: String,
}

#[cfg(unix)]
impl PastaGuard {
    fn disarm(&mut self) {
        self.pasta = None;
    }
}

#[cfg(unix)]
impl Drop for PastaGuard {
    fn drop(&mut self) {
        if let Some((pid, starttime)) = self.pasta.take() {
            let dir = self.dir.clone();
            let tree_key = self.tree_key.clone();
            crate::cleanup::spawn(async move {
                crate::pasta::stop_launched_microvm(pid, starttime, &dir, &tree_key).await;
            });
        }
    }
}

fn now_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// Whether process `vm` may still run (`None`: it had ended at once).
fn is_up(vm: Option<&ProcId>) -> bool {
    vm.is_some_and(|p| p.liveness() != Liveness::Gone)
}

/// The identity of `child`, which was just started ([`process::started`]). One
/// that cannot be told is ended: nothing could end it later.
async fn identify(child: &mut tokio::process::Child) -> Result<Option<ProcId>> {
    let Some(pid) = child.id() else {
        return Ok(None);
    };
    let id = process::started(pid).await;
    if id.is_err() {
        let _ = child.start_kill();
    }
    id
}

/// A microVM's key in the tree book ([`crate::tree`]).
fn tree_key(name: &str) -> String {
    crate::tree::key("microvm", name)
}

fn unsupported_host(vmm: Vmm) -> Option<VmmError> {
    if vmm == Vmm::Vz {
        if let Some(why) = vz::unsupported_reason() {
            return Some(VmmError::other(why));
        }
        if vz::vz_bin().is_none() {
            return Some(VmmError::missing(
                "cua-vz",
                "the macOS microVM monitor ships next to `cua`; set CUA_VZ to its path or put it \
                 in ~/.cua/bin (libs/cua/vz/build.sh builds it)",
            ));
        }
        return None;
    }
    if vmm == Vmm::Qemu {
        // Hardware that cannot work (firmware, a pending restart). The Windows
        // feature and QEMU are set up by the create itself ([`Self::check_whpx`]).
        let w = whpx::status();
        if w != whpx::Whpx::FeatureOff
            && let Some(why) = whpx::unsupported_reason(&w)
        {
            return Some(VmmError::other(why));
        }
        return None;
    }
    if std::env::consts::OS != "linux" {
        return Some(VmmError::Unsupported {
            backend: "firecracker",
            op: "a host other than Linux (microVMs need Linux with KVM)",
        });
    }
    if host::kvm_usable().is_err() {
        return Some(VmmError::missing(
            "/dev/kvm",
            "microVMs need KVM: enable virtualization (or nested virtualization) and add \
             this user to the kvm group",
        ));
    }
    None
}

/// The kernel command line: no PCI, the init's network fixed by `ip=`,
/// quiet, and reboot = exit (Firecracker ends when the guest reboots).
fn boot_args() -> String {
    use cua_microvm_init::{GATEWAY_IP, GUEST_IP};
    format!(
        "console=ttyS0 reboot=k panic=1 pci=off quiet loglevel=3 i8042.noaux i8042.nomux \
         i8042.nopnp i8042.dumbkbd random.trust_cpu=on \
         ip={GUEST_IP}::{GATEWAY_IP}:255.255.255.252::eth0:off"
    )
}

/// QEMU's user-mode network: the guest's address, its gateway and resolver
/// (the stack's fixed ones), and the TCP port of the guest init.
const QEMU_GUEST_IP: &str = "10.0.2.15";
const QEMU_GATEWAY: &str = "10.0.2.2";
const QEMU_DNS: &str = "10.0.2.3";
const QEMU_AGENT_PORT: u16 = 3212;

/// The console's socket in a QEMU microVM's run directory.
const CONSOLE_SOCK: &str = "c.sock";

/// The kernel command line of a QEMU microVM: PCI on (q35), the init's network
/// fixed by `ip=`, its host link a TCP port with a key, quiet, and reboot =
/// exit (QEMU ends when the guest powers off or resets).
fn qemu_boot_args(agent_key: &str) -> String {
    format!(
        "console=ttyS0 reboot=t panic=1 quiet loglevel=3 8250.nr_uarts=1 random.trust_cpu=on \
         ip={QEMU_GUEST_IP}::{QEMU_GATEWAY}:255.255.255.0::eth0:off \
         cua.agent=tcp:{QEMU_AGENT_PORT} cua.key={agent_key} cua.dns={QEMU_DNS}"
    )
}

/// What a QEMU microVM is launched with.
struct QemuLaunch<'a> {
    name: &'a str,
    cpus: u32,
    memory_mb: u64,
    kernel: &'a Path,
    initrd: &'a Path,
    base: &'a Path,
    scratch: &'a Path,
    /// The socket QEMU serves the serial console on.
    console_sock: &'a Path,
    /// Guest port, host port: published on the host's loopback.
    ports: &'a BTreeMap<u16, u16>,
    agent_host_port: u16,
    agent_key: &'a str,
    /// No network at all (published ports still work).
    no_network: bool,
    /// The QMP socket QEMU listens on.
    qmp_sock: &'a Path,
}

/// QEMU's arguments for one microVM: `q35` on WHPX (hardware acceleration
/// only), the image and the scratch disk as virtio block devices in that
/// order (the init mounts `/dev/vda` and `/dev/vdb`), user-mode networking with
/// `hostfwd` for the published ports and the init's link, and the serial
/// console on a socket ([`console::follow`] writes what it says to a file of
/// bounded size; QEMU itself has no such limit, and drops what nobody reads).
fn qemu_args(l: &QemuLaunch<'_>) -> Vec<String> {
    let mut fwd = String::new();
    for (guest, host) in l.ports {
        fwd.push_str(&format!(",hostfwd=tcp:127.0.0.1:{host}-:{guest}"));
    }
    fwd.push_str(&format!(
        ",hostfwd=tcp:127.0.0.1:{}-:{QEMU_AGENT_PORT}",
        l.agent_host_port
    ));
    let restrict = if l.no_network { ",restrict=on" } else { "" };
    let a = |s: &str| s.to_string();
    vec![
        a("-name"),
        format!("cua-microvm-{}", l.name),
        a("-M"),
        a("q35"),
        a("-accel"),
        a("whpx"),
        a("-cpu"),
        a("qemu64"),
        a("-smp"),
        l.cpus.max(1).to_string(),
        a("-m"),
        format!("{}", l.memory_mb.max(256)),
        a("-kernel"),
        l.kernel.display().to_string(),
        a("-initrd"),
        l.initrd.display().to_string(),
        a("-append"),
        qemu_boot_args(l.agent_key),
        a("-display"),
        a("none"),
        a("-monitor"),
        a("none"),
        a("-chardev"),
        format!(
            "socket,id=console,path={},server=on,wait=off",
            l.console_sock.display()
        ),
        a("-serial"),
        a("chardev:console"),
        a("-no-reboot"),
        a("-drive"),
        format!(
            "id=base,file={},format=raw,if=none,readonly=on",
            l.base.display()
        ),
        a("-device"),
        a("virtio-blk-pci,drive=base"),
        a("-drive"),
        // A qcow2 image backed by the shared template: a new VM's disk is a few
        // hundred KiB, and a checkpoint or fork is a copy of what changed.
        format!(
            "id=scratch,file={},format=qcow2,if=none",
            l.scratch.display()
        ),
        a("-device"),
        a("virtio-blk-pci,drive=scratch"),
        a("-netdev"),
        format!("user,id=n0,ipv6=off{restrict}{fwd}"),
        a("-device"),
        a("virtio-net-pci,netdev=n0"),
        a("-device"),
        a("virtio-rng-pci"),
        a("-qmp"),
        format!("unix:{},server=on,wait=off", l.qmp_sock.display()),
    ]
}

/// Whether a Vz microVM boots with no network: always under the secure
/// default (a Mac has no point to enforce rules yet) unless the user chose
/// No protection; else only when asked (`network=none`).
fn vz_no_network(st: &VmState) -> Result<bool> {
    no_network_for(BackendKind::Vz, st)
}

/// [`vz_no_network`] for the runtime `kind` that cannot enforce rules itself
/// (a Mac's `vz`, a Windows microVM, which is `firecracker`).
fn no_network_for(kind: BackendKind, st: &VmState) -> Result<bool> {
    let settings = st.network.clone().unwrap_or_else(|| {
        crate::network::NetworkSettings::migrate(
            &st.egress.clone().unwrap_or_default(),
            st.restrict_network,
        )
    });
    Ok(match crate::network::gate(kind, &st.name, &settings)? {
        Some(crate::network::NetworkPlan::Open { .. }) => false,
        Some(_) => true,
        // Enforced by the gateway; "none" still starts without a NIC.
        None => st.restrict_network || settings.preset == crate::network::NetworkPreset::None,
    })
}

/// The rules a macOS microVM's network gateway enforces: its settings
/// compiled with [`vz_context`] under the secure default, else its old
/// policy alone.
fn vz_rules(st: &VmState) -> Result<(crate::egress::Rules, crate::egress::Domains)> {
    crate::network::vm_rules_named(
        st.network.as_ref(),
        st.egress.as_ref(),
        st.restrict_network,
        &vz_context(),
    )
    .map_err(VmmError::from)
}

/// What a macOS microVM's gateway knows: the guest's resolver is the
/// gateway (open on 53), the host is the gateway's host address (opened
/// only by the localhost preset's ports), and the Mac's own addresses and
/// the daemon's ports stay closed.
fn vz_context() -> crate::network::NetworkContext {
    use cua_microvm_init::GATEWAY_IP;
    let gw: std::net::IpAddr = GATEWAY_IP.parse().expect("a valid gateway");
    let host: std::net::IpAddr = vz::HOST_IP.parse().expect("a valid host address");
    crate::network::NetworkContext {
        resolvers: vec![gw],
        host_aliases: vec![host],
        host_addrs: crate::network::host_addresses(),
        // The tree range: the gateway carries it to the tree's running
        // members only ([`crate::tree`]).
        tree: crate::tree::context_tree(),
        other_trees: vec![],
        daemon_ports: crate::network::daemon_ports(),
    }
}

/// The rules a Firecracker VM's namespace enforces: under the secure
/// default ([`crate::network`]) its settings compiled with
/// [`fc_context`], else its old policy alone.
fn fc_rules(st: &VmState) -> Result<crate::egress::Rules> {
    crate::network::vm_rules(
        st.network.as_ref(),
        st.egress.as_ref(),
        st.restrict_network,
        &fc_context(),
    )
    .map_err(VmmError::from)
}

/// What a Firecracker VM's namespace knows: the guest's resolver is its
/// gateway on 53 (the namespace sends it on to pasta's DNS forward; rules
/// judge the address the guest sent), which is otherwise closed like the
/// host's own addresses (pasta would reach them) and the daemon's ports.
/// The host's loopback is not mapped (`--no-map-gw`).
fn fc_context() -> crate::network::NetworkContext {
    use cua_microvm_init::GATEWAY_IP;
    let gw: std::net::IpAddr = GATEWAY_IP.parse().expect("a valid gateway");
    crate::network::NetworkContext {
        resolvers: vec![gw],
        host_aliases: vec![gw],
        host_addrs: crate::network::host_addresses(),
        // The tree range: the relay in the namespace carries it to the
        // tree's running members only ([`crate::tree`]).
        tree: crate::tree::context_tree(),
        other_trees: vec![],
        daemon_ports: crate::network::daemon_ports(),
    }
}

/// The script run inside the VM's namespace (by `pasta`): the tap device,
/// NAT, port forwards and DNS, then `exec firecracker`.
fn net_script(
    ports: &[u16],
    restrict: bool,
    config: bool,
    egress: &crate::egress::Rules,
    localhost: &[u16],
) -> String {
    use cua_microvm_init::{GATEWAY_IP, GUEST_IP, PREFIX_LEN};
    let mut nat = String::from("*nat\n");
    for p in ports {
        nat.push_str(&format!(
            "-A OUTPUT -d 127.0.0.1/32 -p tcp --dport {p} -j DNAT --to-destination {GUEST_IP}:{p}\n"
        ));
    }
    // The `localhost` preset's ports: the guest's gateway on them is the
    // namespace's loopback, which pasta forwards to the host's (`-T`).
    for p in localhost {
        nat.push_str(&format!(
            "-A PREROUTING -d {GATEWAY_IP}/32 -p tcp --dport {p} -j DNAT --to-destination 127.0.0.1:{p}\n"
        ));
    }
    nat.push_str(&format!(
        "-A POSTROUTING -d {GUEST_IP}/32 -j MASQUERADE\n\
         -A PREROUTING -d {GATEWAY_IP}/32 -p udp --dport 53 -j DNAT --to-destination {DNS_FWD}:53\n\
         -A PREROUTING -d {GATEWAY_IP}/32 -p tcp --dport 53 -j DNAT --to-destination {DNS_FWD}:53\n"
    ));
    if !restrict {
        nat.push_str(&format!(
            "-A POSTROUTING -s {GUEST_IP}/32 ! -d {GATEWAY_IP}/{PREFIX_LEN} -j MASQUERADE\n"
        ));
    }
    // The guest's TCP to its tree goes to the tree relay ([`crate::tree`]).
    nat.push_str(&crate::tree::ns_nat(crate::egress::NsHook::Tap(TAP)));
    nat.push_str("COMMIT\n");
    // pasta answers some segments of a forwarded connection without the
    // ACK flag (window updates); conntrack calls them invalid, they skip the
    // reverse NAT, reach this namespace's own stack, and it resets the
    // guest's connection: every TCP download stalled after the request.
    // Drop what conntrack cannot place instead (and accept window updates as
    // valid, `nf_conntrack_tcp_be_liberal`).
    let mut filter = format!(
        "*filter\n:{chain} - [0:0]\n-A INPUT -m conntrack --ctstate INVALID -j DROP\n",
        chain = crate::egress::NS_CHAIN
    );
    if restrict {
        filter.push_str(&format!(
            "-A FORWARD -s {GUEST_IP}/32 -j DROP\n-A INPUT -s {GUEST_IP}/32 -p udp --dport 53 -j DROP\n"
        ));
    }
    // Its tree carries TCP only: anything else to the tree range stops here.
    filter.push_str(&crate::tree::ns_filter(crate::egress::NsHook::Tap(TAP)));
    // The egress policy: everything the guest sends goes through its chain
    // (empty without one, so `set_egress` only refills it). Destinations
    // are judged as the guest sent them: its DNS to the gateway is the
    // gateway's address, not pasta's forward.
    filter.push_str(&crate::egress::ns_jumps(crate::egress::NsHook::Tap(TAP)));
    filter.push_str(&crate::egress::ns_rules(egress, false, None));
    filter.push_str("COMMIT\n");
    format!(
        "set -e\n\
         printf 'tuntap add tap0 mode tap\\naddr add {GATEWAY_IP}/{PREFIX_LEN} dev tap0\\nlink set tap0 up\\n' | ip -batch -\n\
         echo 1 > /proc/sys/net/ipv4/ip_forward\n\
         echo 1 > /proc/sys/net/ipv4/conf/all/route_localnet\n\
         echo 1 > /proc/sys/net/netfilter/nf_conntrack_tcp_be_liberal 2>/dev/null || true\n\
         iptables-restore <<'EOF'\n{nat}{filter}EOF\n\
         {relay}{guard}\
         exec \"$CUA_FIRECRACKER_BIN\" --api-sock api.sock{}\n",
        if config { " --config-file vm.json" } else { "" },
        relay = crate::tree::relay_start(),
        guard = console::guard(console::MAX_BYTES, console::GUARD_SECS),
    )
}

/// How a VM's read-only image is attached.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BaseFormat {
    /// A compressed squashfs on a virtio block device (each VM caches what
    /// it reads in its own memory).
    #[default]
    Squashfs,
    /// An ext4 image on virtio-pmem, mapped with DAX: every VM reads the
    /// host's page cache, so shared files (a browser) cost memory once per
    /// host. The default.
    ///
    /// Version 2: written by [`ext4`] from the merged layers.
    #[serde(rename = "ext4_dax_v2")]
    Ext4Dax,
    /// An ext4 image an older cua made with external tools. No new VM gets
    /// one; a VM or snapshot that started on one keeps that exact file, whose
    /// block layout its guest kernel remembers.
    #[serde(rename = "ext4_dax")]
    Ext4DaxV1,
}

impl BaseFormat {
    /// `CUA_MICROVM_BASE=squashfs` picks squashfs; ext4 + DAX otherwise.
    pub fn from_env() -> Self {
        match std::env::var("CUA_MICROVM_BASE").as_deref() {
            Ok("squashfs") => BaseFormat::Squashfs,
            _ => BaseFormat::Ext4Dax,
        }
    }

    fn file(self) -> &'static str {
        match self {
            BaseFormat::Squashfs => "rootfs.sqfs",
            BaseFormat::Ext4Dax => "rootfs-v2.ext4",
            BaseFormat::Ext4DaxV1 => "rootfs.ext4",
        }
    }

    fn marker(self) -> &'static str {
        match self {
            BaseFormat::Squashfs => ".complete",
            BaseFormat::Ext4Dax => ".complete-ext4-v2",
            BaseFormat::Ext4DaxV1 => ".complete-ext4",
        }
    }

    /// The name of the VM directory's link to the image (recorded in
    /// snapshots).
    fn link(self) -> &'static str {
        match self {
            BaseFormat::Squashfs => "base.sqfs",
            BaseFormat::Ext4Dax | BaseFormat::Ext4DaxV1 => "base.img",
        }
    }
}

/// Whether file `path` is there with all of its `len` bytes.
fn holds(path: &Path, len: usize) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.len() == len as u64)
}

/// Removes the memory-base links in VM directory `dir` but `keep`.
fn drop_bases(dir: &Path, keep: Option<&Path>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if e.file_name().to_string_lossy().starts_with("mem-base-") && Some(p.as_path()) != keep {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn lock_file(path: &Path) -> Result<std::fs::File> {
    Ok(std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?)
}

/// Opens `path` and takes an exclusive lock on it (blocking), held against
/// other processes too for as long as the returned file is open.
fn lock_exclusive(path: &Path) -> Result<std::fs::File> {
    let f = lock_file(path)?;
    f.lock()?;
    Ok(f)
}

/// [`lock_exclusive`] without waiting: `None` while another has it.
fn try_lock_exclusive(path: &Path) -> Result<Option<std::fs::File>> {
    let f = lock_file(path)?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Moves a finished snapshot to `target`. `false`: one was finished there
/// first, and stays (VMs may be restoring from it).
async fn publish_snapshot(staged: Staged, target: &Path) -> Result<bool> {
    let target = target.to_path_buf();
    let done = target.join("meta.json");
    blocking(move || {
        if done.is_file() {
            return Ok(false);
        }
        // What a removal that was cut short left there.
        let _ = std::fs::remove_dir_all(&target);
        match staged.publish(&target) {
            Ok(()) => Ok(true),
            Err(_) if done.is_file() => Ok(false),
            Err(e) => Err(e.into()),
        }
    })
    .await
}

/// The VM namespace's own address on pasta's link, and its gateway (from
/// the benchmarking range 198.18.0.0/15, which no LAN or VPN uses).
const NS_IP: &str = "198.18.0.2";
const NS_GATEWAY: &str = "198.18.0.1";

/// The guest's link MTU (virtio-net's default).
const GUEST_MTU: u32 = 1500;

/// Where `pasta` forwards the guest's DNS (to the host's resolver).
const DNS_FWD: &str = "169.254.1.53";

/// The guest's tap device in the VM's namespace.
const TAP: &str = "tap0";

impl MicroVmRuntime {
    pub fn new(cfg: MicroVmConfig) -> Self {
        Self {
            cfg,
            locks: std::sync::Mutex::new(HashMap::new()),
            recent_ports: std::sync::Mutex::new(HashMap::new()),
            booting_vcpus: std::sync::atomic::AtomicU32::new(0),
        }
    }

    pub fn with_defaults() -> Self {
        Self::new(MicroVmConfig::default())
    }

    pub fn config(&self) -> &MicroVmConfig {
        &self.cfg
    }

    /// Host checks for `cua runtime doctor`.
    pub async fn report(&self) -> MicroVmReport {
        assets::report(&self.cfg.root).await
    }

    fn lock_for(&self, key: &str) -> Arc<Mutex<()>> {
        let mut m = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        m.entry(key.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// Makes the state root, for its owner only: below it are guests' memory
    /// and disks, and the environment (with its API keys) they boot with.
    fn make_root(&self) -> Result<()> {
        Ok(host::private_dir(&self.cfg.root)?)
    }

    fn instances(&self) -> PathBuf {
        self.cfg.root.join("instances")
    }

    fn dir(&self, name: &str) -> PathBuf {
        self.instances().join(name)
    }

    fn checkpoint_dir(&self, name: &str) -> PathBuf {
        self.cfg.root.join("checkpoints").join(name)
    }

    /// Reserves checkpoint name `name`, against every process, until the
    /// returned file is dropped (or this process ends). `None`: another is
    /// saving or deleting a checkpoint of that name now.
    fn reserve_checkpoint(&self, name: &str) -> Result<Option<std::fs::File>> {
        self.make_root()?;
        let locks = self.cfg.root.join("checkpoints").join(".locks");
        std::fs::create_dir_all(&locks)?;
        try_lock_exclusive(&locks.join(name))
    }

    /// Keeps checkpoint `name` from being deleted until the returned file is
    /// dropped. Waits for a delete that is under way; other users of the
    /// checkpoint are not in the way.
    async fn hold_checkpoint(&self, name: &str) -> Result<std::fs::File> {
        self.make_root()?;
        let locks = self.cfg.root.join("checkpoints").join(".locks");
        std::fs::create_dir_all(&locks)?;
        let path = locks.join(name);
        blocking(move || {
            let f = lock_file(&path)?;
            f.lock_shared()?;
            Ok(f)
        })
        .await
    }

    fn base_dir(&self, base: &str) -> PathBuf {
        self.cfg.root.join("bases").join(base)
    }

    /// Whether the image of `format` in base directory `dir` was finished
    /// and is still whole. An older cua marked images done without syncing
    /// them, so a power loss could leave one cut off next to its marker.
    fn base_complete(&self, dir: &Path, format: BaseFormat) -> bool {
        let whole = Marker::read(&dir.join(format.marker()))
            .is_some_and(|m| publish::is_whole(&dir.join(format.file()), m.size));
        if !whole && dir.join(format.marker()).exists() {
            tracing::warn!(dir = %dir.display(), ?format, "a microVM rootfs is cut off or damaged");
        }
        whole
    }

    /// The image `st` boots from. An error when it is not whole: the guest
    /// must not start on part of a filesystem.
    fn base_image(&self, st: &VmState) -> Result<PathBuf> {
        let dir = self.base_dir(&st.base);
        let image = dir.join(st.base_format.file());
        let size = Marker::read(&dir.join(st.base_format.marker())).and_then(|m| m.size);
        if publish::is_whole(&image, size) {
            return Ok(image);
        }
        Err(VmmError::other(format!(
            "the root filesystem of {} ({}) is missing or cut off; creating a new Space from \
             {} builds it again",
            st.name,
            image.display(),
            st.image
        )))
    }

    fn golden_dir(&self, key: &str) -> PathBuf {
        self.cfg.root.join("golden").join(key)
    }

    /// Persisted state of `name`. Nothing is ever saved under a name that is
    /// not one ([`validate_name`]), so such a name is not found: it must not
    /// lead to a state file, and what is done with it, elsewhere on the host.
    pub fn load(&self, name: &str) -> Result<VmState> {
        validate_name(name).map_err(|_| VmmError::NotFound(name.to_string()))?;
        let p = self.dir(name).join("state.json");
        let raw = std::fs::read(&p).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                VmmError::NotFound(name.to_string())
            } else {
                e.into()
            }
        })?;
        serde_json::from_slice(&raw).map_err(|e| VmmError::State {
            path: p,
            detail: e.to_string(),
        })
    }

    fn save(&self, st: &VmState) -> Result<()> {
        self.make_root()?;
        let dir = self.dir(&st.name);
        std::fs::create_dir_all(&dir)?;
        host::write_private(&dir.join("state.json"), &serde_json::to_vec_pretty(st)?)?;
        Ok(())
    }

    /// [`Self::save`], and a power loss right after does not bring the state
    /// before it back.
    fn save_durable(&self, st: &VmState) -> Result<()> {
        self.save(st)?;
        host::sync_parent(&self.dir(&st.name).join("state.json"))?;
        Ok(())
    }

    fn all_states(&self) -> Vec<VmState> {
        let Ok(rd) = std::fs::read_dir(self.instances()) else {
            return vec![];
        };
        if self.cfg.vmm == Vmm::Qemu {
            // Retired pool members' directories (a claim moved their files by
            // hard link): removed once their VM no longer holds them.
            for e in std::fs::read_dir(self.instances())
                .into_iter()
                .flatten()
                .flatten()
            {
                let dir = e.path();
                if dir.join("retired").is_file() {
                    // Everything but the marker first: a file still open stays,
                    // and the marker with it, for the next look.
                    let mut gone = true;
                    for f in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                        if f.file_name() != "retired" && std::fs::remove_file(f.path()).is_err() {
                            gone = false;
                        }
                    }
                    if gone {
                        let _ = std::fs::remove_dir_all(&dir);
                    }
                }
            }
        }
        let mut v: Vec<VmState> = rd
            .flatten()
            .filter_map(|e| self.load(&e.file_name().to_string_lossy()).ok())
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        if self.cfg.vmm == Vmm::Qemu {
            // VMs another process started (the one before this one, a CLI
            // that is gone): their console is this one's to keep now.
            for (st, id) in v.iter().filter_map(|s| Some((s, s.sock_id.as_ref()?))) {
                if self.running(st) {
                    console::follow(
                        &self.run_dir(id).join(CONSOLE_SOCK),
                        &self.dir(&st.name).join("console.log"),
                    );
                }
            }
        }
        v
    }

    /// The monitor's process of `st`.
    fn process(&self, st: &VmState) -> Found {
        st.process(&self.dir(&st.name))
    }

    fn running(&self, st: &VmState) -> bool {
        st.kind == EntryKind::Instance && self.process(st).running()
    }

    fn status_of(&self, st: &VmState) -> Status {
        if self.running(st) {
            if st.paused {
                Status::Paused
            } else {
                Status::Running
            }
        } else {
            Status::Stopped
        }
    }

    fn endpoints_of(&self, st: &VmState) -> Endpoints {
        Endpoints {
            host: "127.0.0.1".into(),
            ports: st.host_ports.clone(),
            serial_log: Some(self.dir(&st.name).join("console.log")),
            ..Default::default()
        }
    }

    fn instance(&self, st: &VmState) -> Instance {
        Instance {
            name: st.name.clone(),
            backend: self.cfg.vmm.backend(),
            status: self.status_of(st),
            endpoints: self.endpoints_of(st),
            isolation: Isolation::Vm {
                accel: self.cfg.vmm.accel().into(),
            },
            arch: Some(Arch::host()),
        }
    }

    /// `cua-vz`'s socket directory for a run.
    fn run_dir(&self, sock_id: &str) -> PathBuf {
        self.cfg.root.join("run").join(sock_id)
    }

    /// Where VM `name`'s monitor sockets are: its directory (Firecracker),
    /// or its run's socket directory (`cua-vz`).
    fn sock(&self, name: &str, file: &str) -> PathBuf {
        if self.cfg.vmm == Vmm::Vz
            && let Some(id) = self.load(name).ok().and_then(|s| s.sock_id)
        {
            return self.run_dir(&id).join(file);
        }
        self.dir(name).join(file)
    }

    fn agent(&self, name: &str) -> Agent {
        if self.cfg.vmm == Vmm::Qemu
            && let Ok(st) = self.load(name)
            && let (Some(port), Some(key)) = (st.agent_port, st.agent_key)
        {
            return Agent::tcp(format!("127.0.0.1:{port}"), key);
        }
        Agent::new(self.sock(name, "v.sock"))
    }

    fn api(&self, name: &str) -> FcApi {
        FcApi::new(self.dir(name).join("api.sock"))
    }

    fn vz_api(&self, name: &str) -> VzApi {
        VzApi::new(self.sock(name, "api.sock"))
    }

    fn ctl(&self, name: &str) -> Ctl {
        match self.cfg.vmm {
            Vmm::Firecracker => Ctl::Fc(self.api(name)),
            Vmm::Vz => Ctl::Vz(self.vz_api(name)),
            Vmm::Qemu => Ctl::Qemu(
                self.load(name)
                    .ok()
                    .and_then(|s| s.qmp_sock)
                    .unwrap_or_default(),
            ),
        }
    }

    /// The image format new VMs use.
    fn base_format(&self) -> BaseFormat {
        match self.cfg.vmm {
            Vmm::Vz | Vmm::Qemu => BaseFormat::Squashfs,
            Vmm::Firecracker => self.cfg.base_format,
        }
    }

    // ------------------------------------------------------------ images

    /// A rootfs of `format` built for exactly `reference`.
    fn built_base(
        &self,
        reference: &str,
        format: BaseFormat,
        spacesd: Option<&str>,
    ) -> Option<(String, crate::runtime::OciRunConfig)> {
        let rd = std::fs::read_dir(self.cfg.root.join("bases")).ok()?;
        for e in rd.flatten() {
            let dir = e.path();
            let Ok(raw) = std::fs::read(dir.join("image.json")) else {
                continue;
            };
            let Ok(meta) = serde_json::from_slice::<BaseMeta>(&raw) else {
                continue;
            };
            if meta.spacesd.as_deref() == spacesd
                && (meta.reference == reference || meta.pinned.iter().any(|p| p == reference))
                && self.base_complete(&dir, format)
            {
                crate::disk::mark_used(&dir);
                return Some((e.file_name().to_string_lossy().into_owned(), meta.run));
            }
        }
        None
    }

    /// The read-only rootfs of `reference` in `format` (built once per
    /// image digest) and its run config.
    ///
    /// `inject`: the static cua-spacesd to build into the rootfs as one more
    /// layer ([`crate::inject`]), for an image that has none. Such a rootfs
    /// is a base of its own, named by the image digest and the binary.
    async fn ensure_rootfs(
        &self,
        reference: &str,
        creds: Option<&RegistryCredentials>,
        format: BaseFormat,
        inject: Option<&Path>,
    ) -> Result<(String, crate::runtime::OciRunConfig)> {
        let extra = match inject {
            Some(binary) => Some(self.spacesd_layer(binary).await?),
            None => None,
        };
        let sd_id = extra.as_ref().map(|(_, id)| id.as_str());
        // A digest-pinned reference never moves: once built, its rootfs is
        // found without asking the registry.
        if reference.contains("@sha256:")
            && let Some(hit) = self.built_base(reference, format, sd_id)
        {
            return Ok(hit);
        }
        let resolver = self.cfg.resolver.as_ref().ok_or_else(|| {
            VmmError::other("microVM images need an OCI resolver (cua-image); none is configured")
        })?;
        let layers = resolver
            .resolve_rootfs(reference, Arch::host(), creds)
            .await?;
        let mut base = layers
            .digest
            .strip_prefix("sha256:")
            .unwrap_or(&layers.digest)
            .to_string();
        if let Some(id) = sd_id {
            base = format!("{base}-sd{id}");
        }
        let dir = self.base_dir(&base);
        // Remember a pinned spelling so the next start skips the registry.
        let remember = |dir: &Path| -> Result<()> {
            if reference.contains("@sha256:")
                && let Ok(raw) = std::fs::read(dir.join("image.json"))
                && let Ok(mut m) = serde_json::from_slice::<BaseMeta>(&raw)
                && m.reference != reference
                && !m.pinned.iter().any(|p| p == reference)
            {
                m.pinned.push(reference.to_string());
                host::write_durable(&dir.join("image.json"), &serde_json::to_vec_pretty(&m)?)?;
            }
            Ok(())
        };
        if self.base_complete(&dir, format) {
            crate::disk::mark_used(&dir);
            remember(&dir)?;
            return Ok((base, layers.config));
        }
        let lock = self.lock_for(&format!("base:{base}"));
        let _g = lock.lock().await;
        self.make_root()?;
        // Other processes (another daemon, a test) may build it too.
        std::fs::create_dir_all(&dir)?;
        let lock_path = dir.join(".build.lock");
        let _flock = tokio::task::spawn_blocking(move || lock_exclusive(&lock_path))
            .await
            .map_err(|e| VmmError::other(e.to_string()))??;
        if self.base_complete(&dir, format) {
            remember(&dir)?;
            return Ok((base, layers.config));
        }
        publish::sweep(&dir);
        let mut image_layers = layers.layers.clone();
        if let Some((tar, _)) = &extra {
            image_layers.push(tar.clone());
        }
        let total: u64 = image_layers
            .iter()
            .filter_map(|l| std::fs::metadata(l).ok())
            .map(|m| m.len())
            .sum();
        crate::disk::ensure_space(
            &dir,
            // The in-process squashfs writer also keeps the files' contents.
            total.saturating_mul(match format {
                BaseFormat::Ext4Dax | BaseFormat::Ext4DaxV1 => 4,
                BaseFormat::Squashfs if self.cfg.vmm != Vmm::Firecracker => 5,
                BaseFormat::Squashfs => 2,
            }),
            &format!("microVM rootfs of {reference}"),
        )?;
        crate::progress::report(
            crate::progress::Progress::phase(crate::progress::Phase::Creating)
                .detail("building the microVM root filesystem"),
        );
        let out = dir.join(format.file());
        let files = image_layers;
        let started = std::time::Instant::now();
        let native = self.cfg.vmm != Vmm::Firecracker;
        tokio::task::spawn_blocking(move || match format {
            BaseFormat::Squashfs if native => rootfs::build_squashfs_native(&files, &out),
            BaseFormat::Squashfs => rootfs::build_squashfs(&files, &out),
            BaseFormat::Ext4Dax => rootfs::build_ext4(&files, &out),
            BaseFormat::Ext4DaxV1 => Err(VmmError::other(
                "this ext4 rootfs format is no longer built",
            )),
        })
        .await
        .map_err(|e| VmmError::other(e.to_string()))??;
        let recorded = std::fs::read(dir.join("image.json"))
            .is_ok_and(|b| serde_json::from_slice::<BaseMeta>(&b).is_ok());
        if !recorded {
            let meta = BaseMeta {
                reference: reference.to_string(),
                run: layers.config.clone(),
                pinned: vec![],
                spacesd: sd_id.map(str::to_string),
            };
            host::write_durable(&dir.join("image.json"), &serde_json::to_vec_pretty(&meta)?)?;
        } else {
            remember(&dir)?;
        }
        Marker::write(
            &dir.join(format.marker()),
            &layers.digest,
            &dir.join(format.file()),
        )?;
        tracing::info!(
            reference,
            base,
            ?format,
            secs = started.elapsed().as_secs_f64(),
            "built microVM rootfs"
        );
        Ok((base, layers.config))
    }

    /// The layer tar that adds the static cua-spacesd to a rootfs, and the
    /// binary's content id (cached under the microVM root by that id).
    async fn spacesd_layer(&self, binary: &Path) -> Result<(PathBuf, String)> {
        self.make_root()?;
        let binary = binary.to_path_buf();
        let root = self.cfg.root.join("spacesd");
        tokio::task::spawn_blocking(move || {
            let id = crate::inject::content_id(&binary)?;
            let tar = root.join(format!("{id}.tar"));
            let layer = crate::inject::layer_tar(&binary)?;
            if !holds(&tar, layer.len()) {
                std::fs::create_dir_all(&root)?;
                host::write_durable(&tar, &layer)?;
            }
            Ok((tar, id))
        })
        .await
        .map_err(|e| VmmError::other(e.to_string()))?
    }

    /// The initramfs holding the guest init (cached by the init's hash).
    async fn ensure_initrd(&self) -> Result<PathBuf> {
        let init = assets::init_bin().ok_or_else(|| {
            VmmError::missing(
                "cua-microvm-init",
                "the microVM guest init ships next to `cua`; set CUA_MICROVM_INIT to its path \
                 or put it in ~/.cua/bin",
            )
        })?;
        let bytes = tokio::fs::read(&init).await?;
        // The initramfs holds nothing but the init: a dynamically linked
        // one panics the guest kernel ("No working init found").
        match rootfs::elf_interpreter(&bytes) {
            Some(None) => {}
            Some(Some(interp)) => {
                return Err(VmmError::invalid(format!(
                    "the microVM guest init {} is dynamically linked (it asks for {interp}); \
                     it must be static: cargo build --release -p cua-microvm-init --target \
                     x86_64-unknown-linux-musl (or aarch64-unknown-linux-musl)",
                    init.display()
                )));
            }
            None => {
                return Err(VmmError::invalid(format!(
                    "the microVM guest init {} is not a Linux executable",
                    init.display()
                )));
            }
        }
        let hash = format!("{:x}", Sha256::digest(&bytes));
        let p = self
            .cfg
            .root
            .join("initrd")
            .join(format!("{}.cpio", &hash[..16]));
        let cpio = rootfs::initramfs(&bytes);
        if !holds(&p, cpio.len()) {
            std::fs::create_dir_all(p.parent().unwrap_or(&self.cfg.root))?;
            host::write_durable(&p, &cpio)?;
        }
        Ok(p)
    }

    /// The shared, read-only 1 GiB formatted ext4 every QEMU microVM's scratch
    /// disk is backed by (written once, sparse).
    async fn qemu_template(&self) -> Result<PathBuf> {
        let t = self.cfg.root.join("templates").join("scratch-1g.raw");
        if publish::is_whole(&t, Some(1 << 30)) {
            return Ok(t);
        }
        let lock = self.lock_for("tmpl:qemu");
        let _g = lock.lock().await;
        if !publish::is_whole(&t, Some(1 << 30)) {
            std::fs::create_dir_all(t.parent().unwrap_or(&self.cfg.root))?;
            let to = t.clone();
            tokio::task::spawn_blocking(move || {
                rootfs::expand_template(rootfs::SCRATCH_TEMPLATE, &to, 1 << 30)
            })
            .await
            .map_err(|e| VmmError::other(e.to_string()))??;
        }
        Ok(t)
    }

    /// A scratch disk for a QEMU microVM: a qcow2 image of `gib` GiB over
    /// [`Self::qemu_template`] (the guest init grows its ext4 to the size).
    async fn fresh_scratch_qcow2(&self, dest: &Path, gib: u32) -> Result<()> {
        let tmpl = self.qemu_template().await?;
        let img = whpx::qemu_img_bin().ok_or_else(whpx::qemu_missing)?;
        let staged = Staged::file(dest);
        let out = tokio::process::Command::new(img)
            .args(["create", "-q", "-f", "qcow2", "-b"])
            .arg(&tmpl)
            .args(["-F", "raw"])
            .arg(staged.path())
            .arg(format!("{}G", gib.max(1)))
            .stdin(std::process::Stdio::null())
            .output()
            .await?;
        if !out.status.success() {
            return Err(VmmError::Command {
                cmd: "qemu-img create".into(),
                code: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        staged.publish_async(dest).await
    }

    /// Copies a VM's scratch disk to `to`, whole and durable or not at all.
    async fn copy_scratch(&self, from: &Path, to: &Path) -> Result<()> {
        let staged = Staged::file(to);
        self.clone_scratch(from, staged.path()).await?;
        staged.publish_async(to).await
    }

    /// Copies a VM's scratch disk into a directory still being written: a
    /// plain copy of the qcow2 file for QEMU (it holds only what the VM
    /// changed, over the shared template), a sparse copy of the ext4 image
    /// otherwise.
    async fn clone_scratch(&self, from: &Path, to: &Path) -> Result<()> {
        if self.cfg.vmm == Vmm::Qemu {
            tokio::fs::copy(from, to).await?;
            return Ok(());
        }
        rootfs::clone_sparse(from, to).await
    }

    /// A disk-only snapshot of running QEMU VM `st` into `target` (its
    /// scratch disk and `meta.json`, `memory` false: a fork boots it cold).
    /// The guest flushes, the CPUs stop while `qemu-img convert` writes what
    /// the disk holds over the template, and they run again. Whether it was
    /// published (see [`publish_snapshot`]).
    async fn snapshot_to_qemu(
        &self,
        st: &VmState,
        target: &Path,
        meta_name: &str,
        owner: Option<Owner>,
    ) -> Result<bool> {
        let img = whpx::qemu_img_bin().ok_or_else(whpx::qemu_missing)?;
        let tmpl = self.qemu_template().await?;
        let agent = self.agent(&st.name);
        let staged = Staged::dir(target)?;
        let partial = staged.path().to_path_buf();
        let started = std::time::Instant::now();
        if !st.paused {
            let _ = agent.request(&Request::Sync, Duration::from_secs(20)).await;
        }
        let t_sync = started.elapsed();
        let paused = match st.paused {
            true => None,
            false => Some(ResumeGuard::pause(self.ctl(&st.name), owner).await?),
        };
        let snap = async {
            // `-U`: QEMU holds the image open; stopped CPUs mean flushed and quiet.
            let out = tokio::process::Command::new(&img)
                .args(["convert", "-q", "-U", "-f", "qcow2", "-O", "qcow2", "-B"])
                .arg(&tmpl)
                .args(["-F", "raw"])
                .arg(self.dir(&st.name).join("scratch.ext4"))
                .arg(partial.join("scratch.ext4"))
                .stdin(std::process::Stdio::null())
                .output()
                .await?;
            if !out.status.success() {
                return Err(VmmError::Command {
                    cmd: "qemu-img convert".into(),
                    code: out.status.code(),
                    stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
                });
            }
            Ok::<_, VmmError>(())
        }
        .await;
        let t_paused = started.elapsed();
        if let Some(paused) = paused {
            paused.resume().await?;
        }
        snap?;
        tracing::info!(
            name = st.name,
            sync_ms = t_sync.as_millis() as u64,
            paused_ms = (t_paused - t_sync).as_millis() as u64,
            "microVM disk snapshot"
        );
        std::fs::write(
            partial.join("meta.json"),
            serde_json::to_vec_pretty(&self.meta_of(st, meta_name, false))?,
        )?;
        publish_snapshot(staged, target).await
    }

    /// What a QEMU microVM needs first: WHPX, QEMU and its version, each
    /// with what to do about it. What Cua can set up (the Windows feature,
    /// QEMU) is set up here, with one administrator prompt; a restart that
    /// Windows then needs is an error that says so.
    async fn check_whpx(&self) -> Result<()> {
        let mut w = whpx::status();
        // Firmware and restart problems come first: no install fixes them.
        if w != whpx::Whpx::FeatureOff
            && let Some(why) = whpx::unsupported_reason(&w)
        {
            return Err(VmmError::other(why));
        }
        let needs = whpx::needs(&w, whpx::qemu_state_now().await);
        if needs.any() {
            if whpx::provision(needs).await? == whpx::Enabled::RestartNeeded {
                return Err(VmmError::other(whpx::restart_message(needs)));
            }
            w = whpx::status();
        }
        if let Some(why) = whpx::unsupported_reason(&w) {
            return Err(VmmError::other(if needs.feature {
                whpx::restart_message(needs)
            } else {
                why
            }));
        }
        whpx::qemu_bin().ok_or_else(whpx::qemu_missing)?;
        whpx::qemu_img_bin().ok_or_else(whpx::qemu_missing)?;
        Ok(())
    }

    /// A fresh scratch disk at `dest` (a sparse copy of a formatted
    /// template).
    async fn fresh_scratch(&self, dest: &Path, gib: u32) -> Result<()> {
        if self.cfg.vmm == Vmm::Qemu {
            return self.fresh_scratch_qcow2(dest, gib).await;
        }
        if self.cfg.vmm != Vmm::Firecracker {
            // No mkfs.ext4 here: a small formatted ext4 in a file of the
            // asked size, which the guest init grows at boot.
            let (dest, size) = (dest.to_path_buf(), u64::from(gib.max(1)) << 30);
            return tokio::task::spawn_blocking(move || {
                rootfs::expand_template(rootfs::SCRATCH_TEMPLATE, &dest, size)
            })
            .await
            .map_err(|e| VmmError::other(e.to_string()))?;
        }
        let tmpl = self
            .cfg
            .root
            .join("templates")
            .join(format!("scratch-{gib}g.ext4"));
        let size = Some(u64::from(gib) << 30);
        if !publish::is_whole(&tmpl, size) {
            let lock = self.lock_for(&format!("tmpl:{gib}"));
            let _g = lock.lock().await;
            if !publish::is_whole(&tmpl, size) {
                std::fs::create_dir_all(tmpl.parent().unwrap_or(&self.cfg.root))?;
                let t = tmpl.clone();
                tokio::task::spawn_blocking(move || {
                    let _flock = lock_exclusive(&t.with_extension("lock"))?;
                    if publish::is_whole(&t, size) {
                        return Ok(());
                    }
                    if let Some(dir) = t.parent() {
                        publish::sweep(dir);
                    }
                    rootfs::make_ext4(&t, gib)
                })
                .await
                .map_err(|e| VmmError::other(e.to_string()))??;
            }
        }
        rootfs::copy_sparse(&tmpl, dest).await
    }

    // ------------------------------------------------------------ processes

    /// Starts QEMU (WHPX) for `st`: a cold boot of `kernel` and `initrd`
    /// with the image and the scratch disk. Returns once the process runs;
    /// the caller waits for the init.
    async fn launch_qemu(&self, st: &mut VmState, kernel: &Path, initrd: &Path) -> Result<()> {
        let dir = self.dir(&st.name);
        let qemu = whpx::qemu_bin().ok_or_else(whpx::qemu_missing)?;
        let base = self.base_image(st)?;
        let scratch = dir.join("scratch.ext4");
        let console = dir.join("console.log");
        let _ = std::fs::remove_file(&console);
        let _ = std::fs::remove_file(dir.join("console.log.1"));
        let mut host_ports = self.pick_ports(st.ports.len() + 1)?;
        let agent_port = host_ports
            .pop()
            .ok_or_else(|| VmmError::other("no free loopback port"))?;
        st.host_ports = st.ports.iter().copied().zip(host_ports).collect();
        let key = host::random_hex(16)?;
        // A short socket path (a Unix socket path holds 107 bytes): the run directory.
        let sock_id = host::random_hex(4)?;
        let run = self.run_dir(&sock_id);
        std::fs::create_dir_all(&run)?;
        let qmp_sock = run.join("q.sock");
        let console_sock = run.join(CONSOLE_SOCK);
        let args = qemu_args(&QemuLaunch {
            name: &st.name,
            cpus: st.cpus,
            memory_mb: st.memory_mb,
            kernel,
            initrd,
            base: &base,
            scratch: &scratch,
            console_sock: &console_sock,
            ports: &st.host_ports,
            agent_host_port: agent_port,
            agent_key: &key,
            no_network: st.restrict_network,
            qmp_sock: &qmp_sock,
        });
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("qemu.log"))?;
        let mut cmd = tokio::process::Command::new(&qemu);
        cmd.args(&args)
            .current_dir(&dir)
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .kill_on_drop(false);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000 | 0x0000_0200);
        let mut child = cmd
            .spawn()
            .map_err(|e| VmmError::other(format!("qemu: {e}")))?;
        console::follow(&console_sock, &console);
        st.set_process(identify(&mut child).await?);
        st.set_net_process(None);
        st.agent_port = Some(agent_port);
        st.agent_key = Some(key);
        st.qmp_sock = Some(qmp_sock);
        st.sock_id = Some(sock_id);
        st.paused = false;
        // Reap it whenever it exits (the VM outlives this handle).
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
        self.save(st)?;
        Ok(())
    }

    #[cfg(not(unix))]
    async fn launch(&self, _st: &mut VmState, _config: Option<serde_json::Value>) -> Result<()> {
        Err(unix_only("start"))
    }

    /// Starts `pasta` + `firecracker` for `st` (cold boot when `config` is
    /// given, else an empty VMM for a snapshot load) and waits for the API.
    #[cfg(unix)]
    async fn launch(&self, st: &mut VmState, config: Option<serde_json::Value>) -> Result<()> {
        let dir = self.dir(&st.name);
        for f in ["api.sock", "v.sock", "fc.pid"] {
            let _ = std::fs::remove_file(dir.join(f));
        }
        // Firecracker installs on first use; passt is the host's to install.
        let pasta = assets::pasta_bin().ok_or_else(assets::pasta_missing)?;
        let fc = assets::ensure_firecracker().await?;
        let link = dir.join(st.base_format.link());
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(self.base_image(st)?, &link)?;
        if let Some(c) = &config {
            std::fs::write(dir.join("vm.json"), serde_json::to_vec_pretty(c)?)?;
        }
        let localhost =
            crate::network::vm_localhost_ports(st.network.as_ref()).map_err(VmmError::from)?;
        std::fs::write(
            dir.join("net.sh"),
            net_script(
                &st.ports,
                st.restrict_network,
                config.is_some(),
                &fc_rules(st)?,
                &localhost,
            ),
        )?;
        // Its tree: the relay's configuration, or a refusal when its tree
        // has running members and the relay is missing (fail closed).
        let relay = crate::tree::prepare_linux(
            &tree_key(&st.name),
            None,
            &dir,
            crate::tree::ingress_for(st.network.as_ref(), st.restrict_network),
            cua_microvm_init::GUEST_IP,
            None,
        )?;
        let host_ports = self.pick_ports(st.ports.len())?;
        st.host_ports = st.ports.iter().copied().zip(host_ports).collect();
        let mut args: Vec<String> = vec![
            "--config-net".into(),
            "-q".into(),
            "-f".into(),
            "-u".into(),
            "none".into(),
            "-T".into(),
            crate::network::pasta_out_spec(&localhost),
            "-U".into(),
            "none".into(),
            "--dns-forward".into(),
            DNS_FWD.into(),
            // The guest must not reach the host's loopback services (other
            // Spaces' ports, the daemon) through the gateway address.
            "--no-map-gw".into(),
            // The guest's link is 1500 bytes: pasta must not offer TCP
            // peers a larger MSS (with its default 65520 MTU it offers
            // 61440), or replies too big for the guest's link are dropped
            // and every TCP download stalls after the handshake.
            "--mtu".into(),
            GUEST_MTU.to_string(),
            // Not a copy of the host's address (pasta's default): in the
            // namespace that address would be local, and a guest could not
            // reach services on the host's own LAN/VPC address.
            "--address".into(),
            NS_IP.into(),
            "--netmask".into(),
            "30".into(),
            "--gateway".into(),
            NS_GATEWAY.into(),
        ];
        // The forwards land on the namespace's loopback, where `net.sh`
        // DNATs them to the guest; a newer pasta would otherwise deliver
        // them to the namespace's public address ([`crate::pasta`]).
        args.extend(crate::pasta::host_lo_args(&pasta));
        // The host's ports cross into the namespace through cua's own
        // forwarder, not pasta's splice (passt before 2025 adds ~40 ms per
        // round trip; [`crate::nsfwd`]). Without one, pasta's forwards.
        let pairs: Vec<(u16, u16)> = st.host_ports.iter().map(|(g, h)| (*h, *g)).collect();
        let fwd = crate::nsfwd::spawn(&dir, &pairs).await;
        if st.host_ports.is_empty() || fwd.is_some() {
            args.extend(["-t".into(), "none".into()]);
        } else {
            for (g, h) in &st.host_ports {
                args.extend(["-t".into(), format!("127.0.0.1/{h}:{g}")]);
            }
        }
        let script_dir = if dir.is_absolute() {
            dir.clone()
        } else {
            std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone())
        };
        args.extend([
            "--".into(),
            "/bin/sh".into(),
            script_dir.join("net.sh").display().to_string(),
        ]);
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("console.log"))?;
        let mut cmd = tokio::process::Command::new(&pasta);
        crate::pasta::configure_command(&mut cmd);
        cmd.args(&args)
            .current_dir(&dir)
            .env("CUA_FIRECRACKER_BIN", &fc)
            .env(
                "CUA_NETGW_BIN",
                relay.as_deref().map(Path::as_os_str).unwrap_or_default(),
            )
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .process_group(0)
            .kill_on_drop(false);
        let mut child = cmd
            .spawn()
            .map_err(|e| VmmError::other(format!("pasta: {e}")))?;
        st.set_net_process(None);
        st.pasta_pid = child.id();
        let pasta_start = st.pasta_pid.and_then(|p| crate::pasta::record_pid(&dir, p));
        let mut pasta_guard = PastaGuard {
            pasta: st.pasta_pid.map(|p| (p, pasta_start)),
            dir: dir.clone(),
            tree_key: tree_key(&st.name),
        };
        let pasta_id = identify(&mut child).await?;
        // Reap it whenever it exits (the VM outlives this handle).
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
        let api = self.api(&st.name);
        let alive = || is_up(pasta_id.as_ref());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            if dir.join("api.sock").exists()
                && api.wait_ready(Duration::from_millis(50)).await.is_ok()
            {
                break;
            }
            if !alive() {
                return Err(VmmError::other(format!(
                    "the microVM's network namespace (pasta) exited; see {}",
                    dir.join("console.log").display()
                )));
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(VmmError::other("firecracker did not start within 20 s"));
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        // pasta runs its command in new PID namespace: the VMM is pasta's
        // child (the script execs it), seen from here by its host pid.
        st.set_process(st.pasta_pid.and_then(first_child));
        if st.fc_pid.is_none() {
            return Err(VmmError::other(
                "cannot find the firecracker process under pasta",
            ));
        }
        if let (Some(fwd), Some(ns)) = (fwd, st.fc_pid)
            && let Err(e) = fwd.join(ns).await
        {
            // The forwarder is off now: launch again with pasta's forwards.
            tracing::warn!(sandbox = %st.name, error = %e, "port forwarder failed; launching again with pasta's forwards");
            if let Some(vm) = st.fc_process_id.clone() {
                st.set_process(None);
                vm.signal(Signal::Kill);
                for _ in 0..250 {
                    if !is_up(Some(&vm)) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
            if let Some(p) = st.pasta_pid {
                if crate::pasta::stop_process(
                    p,
                    pasta_start,
                    crate::pasta::Target::MicroVm { dir: &dir },
                )
                .await
                {
                    st.pasta_pid = None;
                    crate::pasta::clear_pid_if_matches(&dir, p, pasta_start);
                } else {
                    tracing::warn!(sandbox = %st.name, "pasta helper did not exit or could not be verified");
                }
            }
            pasta_guard.disarm();
            return Box::pin(self.launch(st, config)).await;
        }
        st.paused = false;
        self.save(st)?;
        pasta_guard.disarm();
        Ok(())
    }

    #[cfg(not(unix))]
    async fn launch_vz(
        &self,
        _st: &mut VmState,
        _kernel: &Path,
        _initrd: &Path,
        _restore: Option<&Path>,
        _timeout: Duration,
    ) -> Result<()> {
        Err(unix_only("start"))
    }

    /// Starts `cua-vz` (and the VM's network process) for `st`: a cold boot of
    /// `kernel` and `initrd`, or a restore of the saved state `restore`, which
    /// stays paused. Returns once the VM runs, or is restored.
    #[cfg(unix)]
    async fn launch_vz(
        &self,
        st: &mut VmState,
        kernel: &Path,
        initrd: &Path,
        restore: Option<&Path>,
        timeout: Duration,
    ) -> Result<()> {
        let dir = self.dir(&st.name);
        let bin = vz::vz_bin().ok_or_else(|| {
            VmmError::missing(
                "cua-vz",
                "the macOS microVM monitor ships next to `cua`; set CUA_VZ to its path or put \
                 it in ~/.cua/bin (libs/cua/vz/build.sh builds it)",
            )
        })?;
        // No network when asked, and on a Mac under the secure default
        // unless the user chose No protection (`boot` decided).
        // Secure Spaces runs the network behind the Cua gateway, which
        // enforces the Space's rules; without the experiment it is gvproxy
        // as it always was.
        let secure = crate::network::Mode::from_env() == crate::network::Mode::Secure;
        let (gvproxy, gateway) = if st.restrict_network {
            (None, None)
        } else if secure {
            (
                None,
                Some(crate::netgw::bin().ok_or_else(crate::netgw::missing)?),
            )
        } else {
            (Some(vz::ensure_gvproxy().await?), None)
        };
        let id = host::random_hex(4)?;
        let run = self.run_dir(&id);
        let _ = std::fs::remove_dir_all(&run);
        std::fs::create_dir_all(&run)?;
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o700))?;
        }
        st.sock_id = Some(id);
        let link = dir.join(st.base_format.link());
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(self.base_image(st)?, &link)?;
        let pid_file = dir.join(if secure {
            crate::netgw::PID_FILE
        } else {
            "gvproxy.pid"
        });
        let _ = std::fs::remove_file(&pid_file);
        if gvproxy.is_some() {
            std::fs::write(
                dir.join("gvproxy.yaml"),
                vz::gvproxy_config(&run, &pid_file),
            )?;
        }
        if gateway.is_some() {
            // The rules first: the gateway does not start without them.
            let (rules, domains) = vz_rules(st)?;
            crate::netgw::write_rules_named(&dir, &rules, &domains)?;
            // Its tree: the gateway carries connections to the tree's
            // running members and takes theirs ([`crate::tree`]).
            let joined = crate::tree::join(
                &tree_key(&st.name),
                None,
                &dir,
                crate::tree::ingress_for(st.network.as_ref(), st.restrict_network),
            )?;
            let mut config = vz::gateway_config(&run);
            config["tree"] = crate::tree::GatewayTree {
                sock: joined.sock,
                guest_ip: cua_microvm_init::GUEST_IP.to_string(),
            }
            .config();
            std::fs::write(
                dir.join(crate::netgw::CONFIG_FILE),
                serde_json::to_vec_pretty(&config)?,
            )?;
        }
        let host_ports = self.pick_ports(st.ports.len())?;
        st.host_ports = st.ports.iter().copied().zip(host_ports).collect();
        let forwards: Vec<(u16, u16)> = st.host_ports.iter().map(|(g, h)| (*h, *g)).collect();
        let config = vz::vz_config(&vz::VzLaunch {
            kernel,
            initrd,
            cpus: st.cpus,
            memory_mb: st.memory_mb,
            base: st.base_format.link(),
            sockets: &run,
            gvproxy: gvproxy.as_deref(),
            gateway: gateway.as_deref(),
            forwards: &forwards,
            restore,
        });
        std::fs::write(dir.join("vz.json"), serde_json::to_vec_pretty(&config)?)?;
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("console.log"))?;
        let mut child = tokio::process::Command::new(&bin)
            .arg(&dir)
            .current_dir(&dir)
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .process_group(0)
            .kill_on_drop(false)
            .spawn()
            .map_err(|e| VmmError::other(format!("cua-vz: {e}")))?;
        st.set_process(identify(&mut child).await?);
        let exited = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = exited.clone();
        // Reap it whenever it exits (the VM outlives this handle).
        tokio::spawn(async move {
            let _ = child.wait().await;
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        // Recorded before it is waited for (a restore can take a minute): a
        // start dropped meanwhile leaves a VM that a later one, or a delete,
        // still finds and ends.
        self.save(st)?;
        let api = VzApi::new(run.join("api.sock"));
        // A restore reads the guest's memory before the monitor answers.
        let deadline = tokio::time::Instant::now() + timeout.max(Duration::from_secs(60));
        loop {
            if run.join("api.sock").exists() && api.state().await.is_ok() {
                break;
            }
            if exited.load(std::sync::atomic::Ordering::SeqCst) {
                let tail = std::fs::read(dir.join("console.log")).unwrap_or_default();
                let tail = String::from_utf8_lossy(&tail);
                let why: Vec<&str> = tail.lines().filter(|l| l.starts_with("cua-vz:")).collect();
                st.set_process(None);
                return Err(VmmError::other(format!(
                    "the microVM monitor exited: {}",
                    why.last().copied().unwrap_or("see console.log")
                )));
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(VmmError::other("cua-vz did not start the VM in time"));
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Just written by the gateway, which the monitor started.
        st.set_net_process(
            std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|p| p.trim().parse().ok())
                .and_then(ProcId::of),
        );
        st.paused = false;
        self.save(st)?;
        Ok(())
    }

    fn vm_config(&self, st: &VmState, kernel: &Path, initrd: &Path) -> serde_json::Value {
        let mut c = self.vm_config_blocks(st, kernel, initrd);
        if st.base_format != BaseFormat::Squashfs {
            // The image on virtio-pmem (DAX in the guest); the scratch
            // disk is then the only block device.
            c["drives"] = json!([
                {"drive_id": "scratch", "path_on_host": "scratch.ext4", "is_root_device": false, "is_read_only": false},
            ]);
            c["pmem"] = json!([
                {"id": "base", "path_on_host": st.base_format.link(), "root_device": false, "read_only": true},
            ]);
        }
        c
    }

    fn vm_config_blocks(&self, st: &VmState, kernel: &Path, initrd: &Path) -> serde_json::Value {
        json!({
            "boot-source": {
                "kernel_image_path": kernel,
                "initrd_path": initrd,
                "boot_args": boot_args(),
            },
            "drives": [
                {"drive_id": "base", "path_on_host": "base.sqfs", "is_root_device": false, "is_read_only": true},
                {"drive_id": "scratch", "path_on_host": "scratch.ext4", "is_root_device": false, "is_read_only": false},
            ],
            "network-interfaces": [
                {"iface_id": "eth0", "guest_mac": cua_microvm_init::GUEST_MAC, "host_dev_name": "tap0"}
            ],
            "machine-config": {"vcpu_count": st.cpus.max(1), "mem_size_mib": st.memory_mb.max(256)},
            "vsock": {"guest_cid": 3, "uds_path": "v.sock"},
            // Free page reporting: memory the guest frees goes back to the
            // host (density); the balloon itself stays empty.
            "balloon": {
                "amount_mib": 0,
                "deflate_on_oom": true,
                "stats_polling_interval_s": 0,
                "free_page_reporting": true,
            },
        })
    }

    /// `n` free loopback ports no other VM of this process was handed in
    /// the last minute (a port is free between the pick and pasta's bind).
    fn pick_ports(&self, n: usize) -> Result<Vec<u16>> {
        let mut recent = self.recent_ports.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        recent.retain(|_, at| now.duration_since(*at) < Duration::from_secs(60));
        let mut out = Vec::with_capacity(n);
        let mut tries = 0;
        while out.len() < n {
            tries += 1;
            if tries > 64 * n.max(1) {
                return Err(VmmError::other("no free loopback ports"));
            }
            for p in host::free_ports(n - out.len())? {
                if !recent.contains_key(&p) && !out.contains(&p) {
                    out.push(p);
                }
            }
        }
        for p in &out {
            recent.insert(*p, now);
        }
        Ok(out)
    }

    /// Makes `file` (a memory file VM `name` now equals) the VM's own base:
    /// a hard link in its directory, so the base outlives the snapshot,
    /// fork or golden snapshot it came from; older bases are dropped.
    fn own_base(&self, name: &str, file: &Path) -> Option<MemBase> {
        let dir = self.dir(name);
        let link = dir.join(format!("mem-base-{}", host::random_hex(4).ok()?));
        let kept = match std::fs::hard_link(file, &link) {
            Ok(()) => link.clone(),
            // Another filesystem: the file itself, while it lasts.
            Err(_) => file.to_path_buf(),
        };
        drop_bases(&dir, Some(&kept));
        MemBase::of(&kept)
    }

    /// Kills the VM's processes (no clean shutdown). Fails, with nothing
    /// changed, when it cannot be told whether its monitor still runs: the VM
    /// must then keep its files, and its record of that process.
    async fn kill(&self, st: &mut VmState) -> Result<()> {
        let dir = self.dir(&st.name);
        match self.process(st) {
            Found::Ours(vm) => {
                vm.signal(Signal::Kill);
            }
            Found::Gone => {}
            Found::Unverified(pid) => {
                tracing::warn!(sandbox = %st.name, pid, "a process that may be this VM's was not stopped");
                return Err(process::unverified(&st.name, pid));
            }
        }
        if self.cfg.vmm == Vmm::Firecracker {
            let recorded = crate::pasta::read_pid(&dir);
            let mut all_gone = true;
            if let Some((p, starttime)) = recorded
                && !crate::pasta::stop_process(
                    p,
                    starttime,
                    crate::pasta::Target::MicroVm { dir: &dir },
                )
                .await
            {
                all_gone = false;
            }
            if let Some(p) = st.pasta_pid
                && recorded.is_none_or(|(rp, _)| rp != p)
                && !crate::pasta::stop_process(p, None, crate::pasta::Target::MicroVm { dir: &dir })
                    .await
            {
                all_gone = false;
            }
            if all_gone {
                crate::pasta::clear_pid(&dir);
            } else {
                tracing::warn!(sandbox = %st.name, "pasta helper did not exit or could not be verified");
            }
        } else {
            // The network gateway outlives a killed cua-vz.
            if st.pasta_pid.is_none() {
                // Not recorded by a start that was cut short: what it wrote
                // itself ([`VmState::net_process`] checks that it is ours).
                st.pasta_pid = [crate::netgw::PID_FILE, "gvproxy.pid"]
                    .iter()
                    .find_map(|f| {
                        std::fs::read_to_string(dir.join(f))
                            .ok()?
                            .trim()
                            .parse()
                            .ok()
                    });
            }
            match st.net_process(&dir) {
                Found::Ours(net) => {
                    net.signal(Signal::Term);
                }
                Found::Gone => {}
                Found::Unverified(pid) => {
                    tracing::warn!(sandbox = %st.name, pid, "a process that may be this VM's network was not stopped");
                }
            }
        }
        if let Some(id) = st.sock_id.take() {
            let _ = std::fs::remove_dir_all(self.run_dir(&id));
        }
        #[cfg(unix)]
        crate::nsfwd::stop(&dir);
        st.set_process(None);
        st.set_net_process(None);
        st.paused = false;
        st.host_ports.clear();
        st.mem_base = None;
        drop_bases(&dir, None);
        // Its tree stops sending it connections.
        let _ = crate::tree::leave(&tree_key(&st.name));
        Ok(())
    }

    async fn wait_exit(&self, st: &VmState, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        while tokio::time::Instant::now() < deadline {
            if self.process(st) == Found::Gone {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.process(st) == Found::Gone
    }

    // ------------------------------------------------------------ boot paths

    /// A fresh identity for `st`. An error, never a guessable one, when the
    /// system has no randomness to give.
    fn identity(&self, st: &VmState) -> Result<Identity> {
        Ok(Identity {
            hostname: Some(st.name.clone()),
            token: st.token.clone(),
            token_group: None,
            entropy: Some(host::random_hex(64)?),
            unix_nanos: Some(now_nanos() as u64),
            machine_id: Some(host::random_hex(16)?),
            env: BTreeMap::new(),
        })
    }

    /// The configuration a golden snapshot is keyed by: everything that
    /// shapes the guest before it gets an identity.
    fn golden_key(&self, st: &VmState, initrd: &Path) -> String {
        let monitor = match self.cfg.vmm {
            Vmm::Firecracker => assets::firecracker_bin(),
            Vmm::Vz => vz::vz_bin(),
            Vmm::Qemu => whpx::qemu_bin(),
        };
        let fc = monitor
            .and_then(|p| std::fs::metadata(&p).ok().map(|m| (p, m.len())))
            .map(|(p, n)| format!("{}:{n}", p.display()))
            .unwrap_or_default();
        let mut probe_ports: Vec<u16> = st.probes.iter().filter_map(Probe::port).collect();
        probe_ports.sort_unstable();
        let doc = json!({
            "v": 5,
            "base": st.base,
            "format": st.base_format,
            "cpus": st.cpus,
            "memory_mb": st.memory_mb,
            "disk_gb": st.disk_gb,
            "boot": st.boot,
            "probes": probe_ports,
            "restrict": st.restrict_network,
            // What the recorded guest could reach.
            "network": st.network.as_ref().map(|n| n.rules_only()),
            "egress": st.egress,
            "kernel": assets::KERNEL_VERSION,
            "vmm": self.cfg.vmm,
            "initrd": initrd.file_name().map(|n| n.to_string_lossy().into_owned()),
            "fc": fc,
        });
        let h = Sha256::digest(doc.to_string().as_bytes());
        h.iter().take(12).map(|b| format!("{b:02x}")).collect()
    }

    /// Boots `st` (new or stopped): a pending fork snapshot, else a golden
    /// snapshot of the same configuration (a fresh VM only), else a cold
    /// boot (which records the golden snapshot when warm starts are on).
    async fn boot(&self, st: &mut VmState, fresh: bool, timeout: Duration) -> Result<()> {
        if matches!(self.cfg.vmm, Vmm::Vz | Vmm::Qemu) {
            // Decided before anything keys on it (golden snapshots, the
            // monitor's config): a Mac has no point to enforce rules yet, so
            // no network unless the user chose No protection.
            if st.network.is_none()
                && crate::network::Mode::from_env() == crate::network::Mode::Secure
            {
                st.network = Some(crate::network::NetworkSettings::migrate(
                    &st.egress.clone().unwrap_or_default(),
                    st.restrict_network,
                ));
            }
            st.restrict_network = if self.cfg.vmm == Vmm::Qemu {
                no_network_for(BackendKind::Firecracker, st)?
            } else {
                vz_no_network(st)?
            };
        }
        if let Some(snap) = st.restore_from.clone() {
            return self.restore(st, &snap, timeout, "restore").await;
        }
        let initrd = self.ensure_initrd().await?;
        // A QEMU microVM has no snapshots to warm-start from.
        let warm = self.cfg.warm && fresh && !st.probes.is_empty() && self.cfg.vmm != Vmm::Qemu;
        let key = warm.then(|| self.golden_key(st, &initrd));
        if let Some(k) = &key {
            let g = self.golden_dir(k);
            if g.join("meta.json").is_file() {
                crate::disk::mark_used(&g);
                match self.restore(st, &g, timeout, "warm").await {
                    Ok(()) => return Ok(()),
                    Err(e) => {
                        // A snapshot this host cannot load (a new kernel,
                        // a changed CPU): drop it and boot cold.
                        tracing::warn!(golden = %g.display(), error = %e, "golden snapshot did not restore; booting cold");
                        self.kill(st).await?;
                        let _ = std::fs::remove_dir_all(&g);
                        let _ = std::fs::remove_file(self.dir(&st.name).join("scratch.ext4"));
                    }
                }
            }
        }
        // A golden restore brings its own disk; only a cold boot needs a
        // fresh one.
        let scratch = self.dir(&st.name).join("scratch.ext4");
        if !scratch.is_file() {
            self.fresh_scratch(&scratch, st.disk_gb).await?;
        }
        self.cold_boot(st, &initrd, key, timeout).await
    }

    async fn cold_boot(
        &self,
        st: &mut VmState,
        initrd: &Path,
        golden: Option<String>,
        timeout: Duration,
    ) -> Result<()> {
        // What the host must have comes first, before anything downloads:
        // a host without passt is told what to install, not a raw error.
        if self.cfg.vmm == Vmm::Firecracker {
            assets::pasta_bin().ok_or_else(assets::pasta_missing)?;
            assets::ensure_firecracker().await?;
        }
        if self.cfg.vmm == Vmm::Qemu {
            self.check_whpx().await?;
        }
        let kernel = assets::ensure_kernel(&self.cfg.root).await?;
        crate::progress::report(crate::progress::Progress::phase(
            crate::progress::Phase::Booting,
        ));
        let started = std::time::Instant::now();
        match self.cfg.vmm {
            Vmm::Firecracker => {
                let config = self.vm_config(st, &kernel, initrd);
                self.launch(st, Some(config)).await?;
            }
            Vmm::Vz => self.launch_vz(st, &kernel, initrd, None, timeout).await?,
            Vmm::Qemu => self.launch_qemu(st, &kernel, initrd).await?,
        }
        let agent = self.agent(&st.name);
        let vm = st.fc_process_id.clone();
        agent
            .wait(timeout.min(Duration::from_secs(60)), || is_up(vm.as_ref()))
            .await?;
        // A golden snapshot must not hold this VM's identity: it is applied
        // after the snapshot.
        let mut boot = st.boot.clone();
        if golden.is_none() {
            boot.identity = Some(self.identity(st)?);
        }
        agent
            .request(&Request::Boot(boot), Duration::from_secs(30))
            .await?;
        self.wait_probes(st, timeout).await?;
        tracing::info!(
            name = st.name,
            ms = started.elapsed().as_millis() as u64,
            "microVM booted cold"
        );
        if let Some(k) = golden {
            // Every VM restored from the snapshot inherits whatever the
            // guest was still doing: let the desktop finish starting first.
            let settled = self.quiesce(st, Duration::from_secs(20)).await;
            tracing::debug!(
                name = st.name,
                ms = started.elapsed().as_millis() as u64,
                settled,
                "guest settled before its golden snapshot"
            );
            if let Err(e) = self.record_golden(st, &k).await {
                tracing::warn!(error = %e, "could not record a golden snapshot");
            }
            agent
                .request(
                    &Request::Identity(self.identity(st)?),
                    Duration::from_secs(10),
                )
                .await?;
        }
        st.last_start = Some("cold".into());
        self.save(st)?;
        Ok(())
    }

    /// Lets a restored VM run (`resume`), once its state on disk says that
    /// the snapshot is used. The guest then writes to its disk, and the
    /// snapshot's memory no longer matches it: loading that memory again
    /// would corrupt the disk. So whatever interrupts a start from here on,
    /// the next one boots from the disk.
    async fn run_restored(
        &self,
        st: &mut VmState,
        resume: impl AsyncFnOnce() -> Result<()>,
    ) -> Result<()> {
        st.restore_from = None;
        self.save_durable(st)?;
        resume().await
    }

    /// Restores `snap` into `st` (whose scratch disk is replaced by the
    /// snapshot's), then gives it its identity.
    async fn restore(
        &self,
        st: &mut VmState,
        snap: &Path,
        timeout: Duration,
        how: &str,
    ) -> Result<()> {
        let started = std::time::Instant::now();
        let dir = self.dir(&st.name);
        let scratch = dir.join("scratch.ext4");
        // A fork's own snapshot is used once: its disk moves into place.
        if snap.starts_with(&dir) {
            if snap.join("scratch.ext4").is_file() {
                let (from, to) = (snap.join("scratch.ext4"), scratch.clone());
                blocking(move || Ok(host::publish_file(&from, &to)?)).await?;
            }
        } else {
            rootfs::copy_sparse(&snap.join("scratch.ext4"), &scratch).await?;
        }
        let t_disk = started.elapsed();
        let t_launch;
        match self.cfg.vmm {
            Vmm::Firecracker => {
                self.launch(st, None).await?;
                t_launch = started.elapsed();
                let api = self.api(&st.name);
                if let Err(e) = api.load(&snap.join("vmstate"), &snap.join("mem")).await {
                    let _ = self.kill(st).await;
                    self.save(st)?;
                    return Err(e);
                }
                st.mem_base = self.own_base(&st.name, &snap.join("mem"));
                if let Err(e) = self.run_restored(st, async || api.resume().await).await {
                    let _ = self.kill(st).await;
                    self.save(st)?;
                    return Err(e);
                }
            }
            Vmm::Qemu => return Err(qemu_unsupported("restoring a snapshot")),
            Vmm::Vz => {
                // The saved VM's machine identifier: the framework restores
                // into no other.
                std::fs::copy(snap.join("machine-id"), dir.join("machine-id"))?;
                let kernel = assets::ensure_kernel(&self.cfg.root).await?;
                let initrd = self.ensure_initrd().await?;
                if let Err(e) = self
                    .launch_vz(st, &kernel, &initrd, Some(&snap.join("vzstate")), timeout)
                    .await
                {
                    let _ = self.kill(st).await;
                    self.save(st)?;
                    return Err(e);
                }
                // Restoring is the launch; the guest's memory is its own.
                t_launch = t_disk;
                st.mem_base = None;
                let api = self.vz_api(&st.name);
                if let Err(e) = self.run_restored(st, async || api.resume().await).await {
                    let _ = self.kill(st).await;
                    self.save(st)?;
                    return Err(e);
                }
                // A fork's own snapshot is spent.
                if snap.starts_with(&dir) {
                    let _ = std::fs::remove_dir_all(snap);
                }
            }
        }
        let agent = self.agent(&st.name);
        let vm = st.fc_process_id.clone();
        // A restored guest answers in milliseconds, but on a slow nested
        // host its first page faults can take seconds: allow what a boot
        // gets.
        agent
            .wait(timeout.min(Duration::from_secs(60)), || is_up(vm.as_ref()))
            .await?;
        // The guest holds its snapshot's token file: a VM without a token
        // of its own empties it, so it never opens with another's.
        let mut id = self.identity(st)?;
        id.token.get_or_insert_with(String::new);
        agent
            .request(&Request::Identity(id), Duration::from_secs(10))
            .await?;
        let t_identity = started.elapsed();
        self.wait_probes(st, timeout).await?;
        tracing::info!(
            name = st.name,
            how,
            ms = started.elapsed().as_millis() as u64,
            disk_ms = t_disk.as_millis() as u64,
            vmm_ms = (t_launch - t_disk).as_millis() as u64,
            load_identity_ms = (t_identity - t_launch).as_millis() as u64,
            "microVM restored"
        );
        st.last_start = Some(how.into());
        self.save(st)?;
        Ok(())
    }

    /// Waits (at most `limit`) until the guest's CPUs are nearly idle:
    /// busy under [`QUIET_BUSY`] of the time over two consecutive
    /// [`QUIET_WINDOW`]s. Whether it settled. The commands run in the image's
    /// own shell, which may never answer: `limit` covers them too.
    async fn quiesce(&self, st: &VmState, limit: Duration) -> bool {
        let exec = VsockExec {
            agent: self.agent(&st.name),
        };
        let sample = || async {
            let out = exec
                .exec(crate::exec::ExecRequest::sh("head -n1 /proc/stat").timeout(limit))
                .await
                .ok()?;
            cpu_jiffies(&String::from_utf8_lossy(&out.stdout))
        };
        let settled = async {
            let mut quiet = 0;
            let mut last = sample().await?;
            while quiet < 2 {
                tokio::time::sleep(QUIET_WINDOW).await;
                let now = sample().await?;
                quiet = if is_quiet(last, now) { quiet + 1 } else { 0 };
                last = now;
            }
            Some(())
        };
        matches!(tokio::time::timeout(limit, settled).await, Ok(Some(())))
    }

    async fn wait_probes(&self, st: &VmState, timeout: Duration) -> Result<()> {
        if !st.probes.is_empty() {
            crate::progress::report(crate::progress::Progress::phase(
                crate::progress::Phase::WaitingForServices,
            ));
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let agent = self.agent(&st.name);
        let ep = self.endpoints_of(st);
        for probe in &st.probes {
            loop {
                let ok = match probe {
                    Probe::Tcp { port } => agent.listening(*port).await.unwrap_or(false),
                    other => crate::probe::check(&ep, other).await.unwrap_or(false),
                };
                if ok {
                    break;
                }
                if self.process(st) == Found::Gone {
                    return Err(VmmError::other(format!(
                        "microVM '{}' exited before {probe:?} passed; see {}",
                        st.name,
                        self.dir(&st.name).join("console.log").display()
                    )));
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(VmmError::Timeout {
                        name: st.name.clone(),
                        secs: timeout.as_secs(),
                        detail: format!("probe {probe:?} never passed"),
                    });
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------ snapshots

    /// A tmpfs directory with room for `bytes`, where snapshots are written
    /// first (Firecracker syncs its memory file; on a network disk that is
    /// slow, on tmpfs it is a memory copy).
    fn stage_dir(&self, bytes: u64) -> Option<PathBuf> {
        let base = match &self.cfg.stage {
            Some(dir) => {
                std::fs::create_dir_all(dir).ok()?;
                dir.clone()
            }
            None => crate::shm::user_dir("cua-microvm")?,
        };
        let free = crate::disk::space(&base).map(|s| s.available).unwrap_or(0);
        (free > bytes.saturating_add(bytes / 4)).then_some(base)
    }

    /// Writes a snapshot of running `st` into `target` (memory, device
    /// state, a copy of its disk and `meta.json`). The VM is paused for the
    /// snapshot and the disk copy, and resumed after unless it was paused
    /// already.
    ///
    /// A VM whose memory is known to equal a file ([`VmState::mem_base`])
    /// writes only the pages changed since (a diff snapshot, while paused),
    /// and the full memory file is that file's copy with them laid over it
    /// (after it resumes). Returns the memory file the VM now equals, when
    /// it tracks its writes: the caller records it as its new base. Also
    /// whether it was published (see [`publish_snapshot`]).
    ///
    /// Callers go through [`Self::snapshot_vm`], which keeps the VM's
    /// recorded base right when this fails half way.
    async fn snapshot_to(
        &self,
        st: &VmState,
        target: &Path,
        meta_name: &str,
        owner: Option<Owner>,
    ) -> Result<(bool, Option<MemBase>)> {
        if self.cfg.vmm == Vmm::Vz {
            let published = self.snapshot_to_vz(st, target, meta_name, owner).await?;
            return Ok((published, None));
        }
        let agent = self.agent(&st.name);
        let api = self.api(&st.name);
        let staged = Staged::dir(target)?;
        let partial = staged.path().to_path_buf();
        let tracks = st.mem_base.is_some();
        let base = st.mem_base.clone().filter(MemBase::intact);
        let mem_bytes = st.memory_mb << 20;
        let stage = match self.stage_dir(mem_bytes) {
            Some(d) => {
                publish::sweep(&d);
                Some(Staged::dir(&d.join(&st.name))?)
            }
            None => None,
        };
        let write_dir = stage.as_ref().unwrap_or(&staged).path().to_path_buf();
        let started = std::time::Instant::now();
        if !st.paused {
            // Flush the guest's dirty pages: the disk copy is then usable
            // on its own (a cold fork).
            let _ = agent.request(&Request::Sync, Duration::from_secs(20)).await;
        }
        let t_sync = started.elapsed();
        let paused = match st.paused {
            true => None,
            false => Some(ResumeGuard::pause(self.ctl(&st.name), owner).await?),
        };
        let mut t_mem = t_sync;
        let snap = async {
            api.snapshot(
                &write_dir.join("vmstate"),
                &write_dir.join("mem"),
                base.is_some(),
            )
            .await?;
            t_mem = started.elapsed();
            // On disk once the VM runs again: it is paused for this.
            rootfs::clone_sparse(
                &self.dir(&st.name).join("scratch.ext4"),
                &partial.join("scratch.ext4"),
            )
            .await
        }
        .await;
        if let Some(paused) = paused {
            paused.resume().await?;
        }
        let t_paused = started.elapsed();
        snap?;
        let built = async {
            if let Some(b) = &base {
                // The full memory: the base's copy with the changed pages
                // laid over it.
                rootfs::clone_sparse(&b.path, &partial.join("mem")).await?;
                let (diff, full) = (write_dir.join("mem"), partial.join("mem"));
                tokio::task::spawn_blocking(move || rootfs::overlay_data(&diff, &full))
                    .await
                    .map_err(|e| VmmError::other(e.to_string()))??;
                if write_dir != partial {
                    rootfs::clone_sparse(&write_dir.join("vmstate"), &partial.join("vmstate"))
                        .await?;
                }
            } else if write_dir != partial {
                for f in ["vmstate", "mem"] {
                    rootfs::clone_sparse(&write_dir.join(f), &partial.join(f)).await?;
                }
            }
            Ok::<_, VmmError>(())
        }
        .await;
        drop(stage);
        built?;
        tracing::debug!(
            name = st.name,
            diff = base.is_some(),
            sync_ms = t_sync.as_millis() as u64,
            memory_ms = (t_mem - t_sync).as_millis() as u64,
            paused_ms = (t_paused - t_sync).as_millis() as u64,
            build_ms = (started.elapsed() - t_paused).as_millis() as u64,
            "microVM snapshot"
        );
        let meta = SnapshotMeta {
            name: meta_name.to_string(),
            source: Some(st.name.clone()),
            image: st.image.clone(),
            base: st.base.clone(),
            base_format: st.base_format,
            cpus: st.cpus,
            memory_mb: st.memory_mb,
            disk_gb: st.disk_gb,
            ports: st.ports.clone(),
            boot: st.boot.clone(),
            probes: st.probes.clone(),
            restrict_network: st.restrict_network,
            egress: st.egress.clone(),
            network: st.network.clone(),
            memory: true,
            created_at: host::now_secs(),
            pinned: false,
        };
        std::fs::write(partial.join("meta.json"), serde_json::to_vec_pretty(&meta)?)?;
        // Never replace a snapshot another process finished first (VMs may
        // be restoring from it): keep the one that is there. The VM then
        // has no file it equals: its next snapshot is a full one.
        let published = publish_snapshot(staged, target).await?;
        let base = (published && tracks)
            .then(|| self.own_base(&st.name, &target.join("mem")))
            .flatten();
        Ok((published, base))
    }

    /// Snapshots running `st` into `target` and records the memory file it
    /// then equals. Whether the snapshot was published (see
    /// [`publish_snapshot`]).
    async fn snapshot_vm(
        &self,
        mut st: VmState,
        target: &Path,
        meta_name: &str,
        owner: Owner,
    ) -> Result<bool> {
        let before = st.clone();
        if st.mem_base.take().is_some() {
            // Taking a snapshot starts the VM's record of changed pages over,
            // so its base is right no more, even if the snapshot then fails:
            // a later one on top of it would miss those pages.
            self.save(&st)?;
        }
        let (published, base) = self
            .snapshot_to(&before, target, meta_name, Some(owner))
            .await?;
        if base.is_some() {
            st.mem_base = base;
            self.save(&st)?;
        }
        Ok(published)
    }

    /// [`Self::snapshot_to`] under `cua-vz`: the framework's saved state of
    /// the paused VM (`vzstate`), an APFS clone of its disk and its machine
    /// identifier. The VM is paused for the save and the clone. Whether it was
    /// published (see [`publish_snapshot`]).
    async fn snapshot_to_vz(
        &self,
        st: &VmState,
        target: &Path,
        meta_name: &str,
        owner: Option<Owner>,
    ) -> Result<bool> {
        let agent = self.agent(&st.name);
        let api = self.vz_api(&st.name);
        let dir = self.dir(&st.name);
        let staged = Staged::dir(target)?;
        let partial = staged.path().to_path_buf();
        let started = std::time::Instant::now();
        if !st.paused {
            // Flush the guest's dirty pages: the disk clone is then usable
            // on its own (a cold fork).
            let _ = agent.request(&Request::Sync, Duration::from_secs(20)).await;
        }
        let t_sync = started.elapsed();
        let paused = match st.paused {
            true => None,
            false => Some(ResumeGuard::pause(self.ctl(&st.name), owner).await?),
        };
        let snap = async {
            api.save(&partial.join("vzstate")).await?;
            rootfs::clone_sparse(&dir.join("scratch.ext4"), &partial.join("scratch.ext4")).await?;
            std::fs::copy(dir.join("machine-id"), partial.join("machine-id"))?;
            Ok::<_, VmmError>(())
        }
        .await;
        let t_paused = started.elapsed();
        if let Some(paused) = paused {
            paused.resume().await?;
        }
        snap?;
        let state_bytes = std::fs::metadata(partial.join("vzstate"))
            .map(|m| m.len())
            .unwrap_or(0);
        tracing::info!(
            name = st.name,
            sync_ms = t_sync.as_millis() as u64,
            paused_ms = (t_paused - t_sync).as_millis() as u64,
            state_mib = state_bytes >> 20,
            "microVM snapshot"
        );
        let meta = self.meta_of(st, meta_name, true);
        std::fs::write(partial.join("meta.json"), serde_json::to_vec_pretty(&meta)?)?;
        publish_snapshot(staged, target).await
    }

    async fn record_golden(&self, st: &VmState, key: &str) -> Result<()> {
        let lock = self.lock_for(&format!("golden:{key}"));
        let Ok(_g) = lock.try_lock() else {
            return Ok(());
        };
        let target = self.golden_dir(key);
        if target.join("meta.json").is_file() {
            return Ok(());
        }
        let all = target.parent().unwrap_or(&self.cfg.root);
        std::fs::create_dir_all(all)?;
        publish::sweep(all);
        // Every VM restored from it would share its cua-spacesd's
        // per-machine secrets unless that cua-spacesd renews them
        // ([`crate::identity_gate`]); a guest awaiting its token still
        // answers `GetCapabilities`.
        if let Some(port) = st.host_ports.get(&crate::identity_gate::SPACESD_PORT) {
            let rev =
                crate::identity_gate::revision_at(&format!("http://127.0.0.1:{port}"), None).await;
            if !crate::identity_gate::renews_identity(rev) {
                return Err(VmmError::other(format!(
                    "this image's cua-spacesd (protocol revision {}) cannot become a new \
                     machine, so its VMs boot cold rather than share one snapshot's keys",
                    rev.map_or("unknown".to_string(), |r| r.to_string())
                )));
            }
        }
        let started = std::time::Instant::now();
        // A golden snapshot comes from a cold boot, which tracks no writes.
        self.snapshot_to(st, &target, key, None).await?;
        tracing::info!(
            key,
            ms = started.elapsed().as_millis() as u64,
            "recorded a golden microVM snapshot"
        );
        self.gc_golden();
        Ok(())
    }

    fn gc_golden(&self) {
        let Ok(rd) = std::fs::read_dir(self.cfg.root.join("golden")) else {
            return;
        };
        let mut dirs: Vec<(std::time::SystemTime, PathBuf)> = rd
            .flatten()
            // Hidden: one still being written.
            .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
            .filter(|e| e.path().join("meta.json").is_file())
            .map(|e| {
                let t = crate::disk::last_used(&e.path())
                    .or_else(|| e.metadata().and_then(|m| m.modified()).ok())
                    .unwrap_or(std::time::UNIX_EPOCH);
                (t, e.path())
            })
            .collect();
        dirs.sort();
        while dirs.len() > MAX_GOLDEN {
            let (_, p) = dirs.remove(0);
            let _ = std::fs::remove_dir_all(p);
        }
    }

    /// Drops every golden snapshot (the next start of each configuration
    /// boots cold).
    pub fn clear_golden(&self) -> Result<()> {
        let g = self.cfg.root.join("golden");
        if g.exists() {
            std::fs::remove_dir_all(g)?;
        }
        Ok(())
    }

    /// Reserves `cpus` vCPUs for a boot, or says why the host is full.
    fn reserve_vcpus(&self, cpus: u32) -> Result<VcpuReservation<'_>> {
        use std::sync::atomic::Ordering;
        let limit = vcpu_limit();
        let running: u32 = self
            .all_states()
            .iter()
            .filter(|s| self.running(s))
            .map(|s| s.cpus)
            .sum();
        let booting = self.booting_vcpus.fetch_add(cpus, Ordering::SeqCst);
        let r = VcpuReservation(&self.booting_vcpus, cpus);
        if running + booting + cpus > limit {
            return Err(VmmError::invalid(format!(
                "this host already runs {} microVM vCPUs and {limit} is its limit \
                 (CUA_MICROVM_MAX_VCPUS); stop a Space or give Spaces fewer CPUs",
                running + booting
            )));
        }
        Ok(r)
    }

    fn new_state(&self, name: &str, meta: &SnapshotMeta) -> VmState {
        VmState {
            name: name.to_string(),
            kind: EntryKind::Instance,
            image: meta.image.clone(),
            base: meta.base.clone(),
            base_format: meta.base_format,
            cpus: meta.cpus,
            memory_mb: meta.memory_mb,
            disk_gb: meta.disk_gb,
            ports: meta.ports.clone(),
            host_ports: BTreeMap::new(),
            boot: meta.boot.clone(),
            token: None,
            probes: meta.probes.clone(),
            restrict_network: meta.restrict_network,
            egress: meta.egress.clone(),
            network: meta.network.clone(),
            pasta_pid: None,
            net_process_id: None,
            fc_pid: None,
            fc_process_id: None,
            sock_id: None,
            agent_port: None,
            agent_key: None,
            qmp_sock: None,
            paused: false,
            restore_from: None,
            source: Some(meta.name.clone()),
            labels: BTreeMap::new(),
            last_start: None,
            pool_member: false,
            mem_base: None,
            standby_of: None,
            standby_ready: false,
            created_at: host::now_secs(),
        }
    }

    /// How many warm standbys the host keeps (`CUA_MICROVM_STANDBY`, default 2,
    /// 0 turns them off). Only QEMU on Windows has them: elsewhere a fork
    /// restores memory and is already fast.
    fn standby_limit(&self) -> usize {
        if self.cfg.vmm != Vmm::Qemu {
            return 0;
        }
        std::env::var("CUA_MICROVM_STANDBY")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(2)
    }

    /// The standbys of this host (every state, ready or not).
    fn standbys(&self) -> Vec<VmState> {
        self.all_states()
            .into_iter()
            .filter(|s| s.standby_of.is_some())
            .collect()
    }

    /// Removes the standbys nobody can use: those of a deleted checkpoint,
    /// those that never finished booting (the process that built one died),
    /// and those idle past `CUA_MICROVM_STANDBY_TTL_MIN` (default 30 minutes).
    async fn reap_standbys(&self) {
        let ttl = std::env::var("CUA_MICROVM_STANDBY_TTL_MIN")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(30)
            * 60;
        let now = host::now_secs();
        for s in self.standbys() {
            let ckpt = s.standby_of.clone().unwrap_or_default();
            let age = now.saturating_sub(s.created_at);
            let dead = !self.checkpoint_dir(&ckpt).join("meta.json").is_file()
                || (!s.standby_ready && age > 180)
                || (s.standby_ready && (age > ttl || !self.running(&s)));
            if dead {
                let _ = Runtime::delete(self, &s.name).await;
            }
        }
    }

    /// Boots one standby of `checkpoint` and leaves it paused. Best effort: a
    /// host short of memory or CPU, or a checkpoint that already has one (or
    /// is at the limit), makes none.
    ///
    /// `demand`: a fork of the checkpoint asked for it (it is in use): it may
    /// replace the oldest standby of another checkpoint when the host is at the
    /// limit, and the checkpoint may have as many as the limit. Made when a
    /// checkpoint is saved, one fills a free slot only.
    pub async fn make_standby(&self, checkpoint: &str, demand: bool) -> Result<()> {
        let limit = self.standby_limit();
        if limit == 0 {
            return Ok(());
        }
        self.reap_standbys().await;
        let ckpt = self.checkpoint_dir(checkpoint);
        let Some(meta) = self.read_meta(&ckpt).filter(|m| !m.memory) else {
            return Ok(());
        };
        let mut have = self.standbys();
        let own = have
            .iter()
            .filter(|s| s.standby_of.as_deref() == Some(checkpoint))
            .count();
        if own >= if demand { limit } else { 1 } {
            return Ok(());
        }
        if have.len() >= limit {
            // Full: a fork's demand replaces the oldest ready standby of another
            // checkpoint; a new checkpoint waits for a free slot.
            let oldest = have
                .iter()
                .filter(|s| s.standby_ready && s.standby_of.as_deref() != Some(checkpoint))
                .min_by_key(|s| s.created_at)
                .map(|s| s.name.clone());
            match oldest {
                Some(n) if demand => {
                    let _ = Runtime::delete(self, &n).await;
                    have.retain(|s| s.name != n);
                }
                _ => return Ok(()),
            }
            if have.len() >= limit {
                return Ok(());
            }
        }
        // Not when the host is short of memory: a standby holds the guest's
        // pages for as long as it waits.
        #[cfg(windows)]
        if let Some(m) = crate::density::host_memory() {
            let need = meta.memory_mb + m.total_mb * 15 / 100;
            if m.available_mb < need {
                return Ok(());
            }
        }
        let name = format!("sb-{}", host::random_hex(4)?);
        let mut st = self.new_state(&name, &meta);
        st.standby_of = Some(checkpoint.to_string());
        let dir = self.dir(&name);
        let built = async {
            std::fs::create_dir_all(&dir)?;
            self.copy_scratch(&ckpt.join("scratch.ext4"), &dir.join("scratch.ext4"))
                .await?;
            self.save(&st)?;
            let _vcpus = self.reserve_vcpus(st.cpus)?;
            self.boot(&mut st, false, Duration::from_secs(90)).await?;
            self.ctl(&st.name).pause().await?;
            st.paused = true;
            st.standby_ready = true;
            self.save(&st)
        }
        .await;
        if let Err(e) = built {
            let _ = self.kill(&mut st).await;
            let _ = Runtime::delete(self, &name).await;
            return Err(e);
        }
        Ok(())
    }

    /// Starts making a standby of `checkpoint` in the background (its own
    /// runtime over the same files; the standby is taken only once marked
    /// ready, which is the last thing written).
    fn spawn_standby(&self, checkpoint: &str, demand: bool) {
        let limit = self.standby_limit();
        if limit == 0 {
            return;
        }
        // As many as are missing, built at once (a standby takes about as long
        // as a cold boot, so a burst of forks is served only by what is ready).
        let want = if demand { limit } else { 1 };
        let have = self
            .standbys()
            .iter()
            .filter(|s| s.standby_of.as_deref() == Some(checkpoint))
            .count();
        let Ok(h) = tokio::runtime::Handle::try_current() else {
            return;
        };
        for i in 0..want.saturating_sub(have) {
            let cfg = self.cfg.clone();
            let name = checkpoint.to_string();
            h.spawn(async move {
                // Built one after another in the check, so each sees the room
                // the earlier ones left.
                tokio::time::sleep(Duration::from_millis(50 * i as u64)).await;
                let _ = MicroVmRuntime::new(cfg).make_standby(&name, demand).await;
            });
        }
    }

    /// Gives a ready standby of `checkpoint` the name `new_name` (the claim of a
    /// pool member: its files get a second name, it resumes). `None` when
    /// there is none, or the claim failed.
    async fn take_standby(&self, checkpoint: &str, new_name: &str) -> Option<()> {
        let ready = |s: &VmState| {
            s.standby_of.as_deref() == Some(checkpoint) && s.standby_ready && self.running(s)
        };
        let s = self.standbys().into_iter().find(ready)?;
        {
            let lock = self.lock_for(&s.name);
            let _g = lock.lock().await;
            // Unless another fork took it, or it was reaped, meanwhile.
            let mut s = self.load(&s.name).ok().filter(ready)?;
            s.pool_member = true;
            s.standby_of = None;
            s.standby_ready = false;
            self.save(&s).ok()?;
        }
        match Runtime::claim(self, &s.name, new_name, &ClaimIdentity::default()).await {
            Ok(_) => Some(()),
            Err(_) => {
                let _ = Runtime::delete(self, &s.name).await;
                None
            }
        }
    }

    fn meta_of(&self, st: &VmState, name: &str, memory: bool) -> SnapshotMeta {
        SnapshotMeta {
            name: name.to_string(),
            source: Some(st.name.clone()),
            image: st.image.clone(),
            base: st.base.clone(),
            base_format: st.base_format,
            cpus: st.cpus,
            memory_mb: st.memory_mb,
            disk_gb: st.disk_gb,
            ports: st.ports.clone(),
            boot: st.boot.clone(),
            probes: st.probes.clone(),
            restrict_network: st.restrict_network,
            egress: st.egress.clone(),
            network: st.network.clone(),
            memory,
            created_at: host::now_secs(),
            pinned: false,
        }
    }

    /// Builds the boot config of a new VM from its image and spec.
    fn workload(
        spec: &StartSpec,
        run: &crate::runtime::OciRunConfig,
    ) -> Result<(BootConfig, Option<String>)> {
        let injected = spec.inject_spacesd.is_some();
        let argv = if injected {
            // The injected cua-spacesd runs the image's command (or the
            // Space's own) with the image's user and working directory.
            crate::inject::wrapper_command(run, spec.command.as_deref())
        } else {
            match spec.command.as_ref().filter(|c| !c.is_empty()) {
                Some(c) => c.clone(),
                None => run
                    .entrypoint
                    .iter()
                    .chain(run.cmd.iter())
                    .cloned()
                    .collect(),
            }
        };
        if argv.is_empty() {
            return Err(VmmError::invalid(
                "the image has no ENTRYPOINT or CMD; give the Space a command",
            ));
        }
        let mut env: Vec<(String, String)> = run
            .env
            .iter()
            .filter_map(|kv| {
                kv.split_once('=')
                    .map(|(k, v)| (k.to_string(), v.to_string()))
            })
            .collect();
        let mut token = None;
        for (k, v) in &spec.env {
            if TOKEN_VARS.contains(&k.as_str()) {
                if token.is_none() || k == "CUA_SPACESD_TOKEN" {
                    token = Some(v.clone());
                }
                continue;
            }
            env.retain(|(key, _)| key != k);
            env.push((k.clone(), v.clone()));
        }
        if token.is_some() || spec.pool_member {
            // cua-spacesd follows the token file the init writes (and
            // rewrites after every restore). A pool member has no token
            // yet but boots the same way, so it shares the golden snapshot
            // of Spaces of its shape and its claim's token takes effect.
            env.retain(|(k, _)| k != "CUA_ENV_AWAIT_TOKEN_FILE");
            env.push(("CUA_ENV_AWAIT_TOKEN_FILE".into(), "1".into()));
        }
        Ok((
            BootConfig {
                argv,
                env,
                workdir: run.working_dir.clone().filter(|w| !w.is_empty()),
                // The injected supervisor starts as root and drops to the
                // image's user for the command.
                user: run
                    .user
                    .clone()
                    .filter(|u| !u.is_empty())
                    .filter(|_| !injected),
                identity: None,
            },
            token,
        ))
    }

    /// Shared deletion body once the per-name lock is held and `st` is loaded.
    async fn delete_locked(&self, name: &str, mut st: VmState) -> Result<()> {
        // The pid is gone from `st` once killed: wait for the process itself, then
        // remove the directory (Windows refuses while the VMM holds its files open).
        let vm = self.process(&st);
        self.kill(&mut st).await?;
        if let Found::Ours(vm) = vm {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while is_up(Some(&vm)) && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        let dir = self.dir(name);
        let mut tries = 0;
        loop {
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => break,
                Err(e) if cfg!(windows) && tries < 40 && dir.exists() => {
                    tries += 1;
                    let _ = e;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
}

#[async_trait]
impl Runtime for MicroVmRuntime {
    fn kind(&self) -> BackendKind {
        self.cfg.vmm.backend()
    }

    async fn ensure_base(&self, image: &ImageSource, base_name: &str) -> Result<CheckpointInfo> {
        validate_name(base_name)?;
        let ImageSource::Oci { reference } = image else {
            return Err(VmmError::invalid("microVM bases are OCI images"));
        };
        let (base, run) = self
            .ensure_rootfs(reference, None, self.base_format(), None)
            .await?;
        if self.load(base_name).is_err() {
            let spec = StartSpec::new(base_name, image.clone());
            let (boot, _) = Self::workload(&spec, &run)?;
            let meta = SnapshotMeta {
                name: base_name.into(),
                source: None,
                image: reference.clone(),
                base,
                base_format: self.base_format(),
                cpus: spec.cpus,
                memory_mb: spec.memory_mb,
                disk_gb: DEFAULT_DISK_GB,
                ports: vec![],
                boot,
                probes: vec![],
                restrict_network: false,
                egress: None,
                network: None,
                memory: false,
                created_at: host::now_secs(),
                pinned: false,
            };
            let mut st = self.new_state(base_name, &meta);
            st.kind = EntryKind::Base;
            st.source = Some(reference.clone());
            self.save(&st)?;
        }
        Ok(CheckpointInfo::now(
            base_name,
            self.cfg.vmm.backend(),
            Some(reference.clone()),
        ))
    }

    async fn start(&self, spec: &StartSpec) -> Result<Instance> {
        validate_name(&spec.name)?;
        if let Some(e) = unsupported_host(self.cfg.vmm) {
            return Err(e);
        }
        if self.cfg.vmm == Vmm::Qemu {
            // Before the image downloads: set up what is missing, or say why not.
            self.check_whpx().await?;
        }
        reject_sidecars(self.cfg.vmm.backend(), spec)?;
        crate::types::reject_mounts(self.cfg.vmm.backend(), spec)?;
        // Under the secure default a Vz microVM starts without network
        // instead of refusing its lists (`vz_no_network`).
        if crate::network::gate(
            self.cfg.vmm.backend(),
            &spec.name,
            &crate::network::spec_settings(spec),
        )?
        .is_none()
        {
            crate::egress::check(self.cfg.vmm.backend(), &spec.egress)?;
        }
        reject_gpu(self.cfg.vmm.backend(), spec, &[])?;
        if spec.arch.is_some_and(|a| a != Arch::host()) {
            return Err(VmmError::invalid(format!(
                "a microVM runs the host's architecture ({}); this image is {}",
                Arch::host().oci(),
                spec.effective_arch().oci()
            )));
        }
        let lock = self.lock_for(&spec.name);
        let _g = lock.lock().await;
        if let Ok(mut st) = self.load(&spec.name) {
            if let Some(want) = spec.labels.get(LABEL_CREATE).filter(|v| !v.is_empty())
                && st.labels.get(LABEL_CREATE) != Some(want)
            {
                return Err(VmmError::AlreadyExists(spec.name.clone()));
            }
            if st.kind == EntryKind::Base {
                return Err(VmmError::invalid(format!(
                    "{} is a base, not a VM",
                    spec.name
                )));
            }
            // Its tree (the start spec's), recorded only after ownership is confirmed.
            crate::tree::assign(&tree_key(&spec.name), spec.tree.as_deref())?;
            // A monitor whose fork was never let run (the process starting
            // it ended first) holds a paused VM: it starts over below.
            if self.running(&st) && st.restore_from.is_none() {
                if st.paused {
                    self.ctl(&st.name).resume().await?;
                    st.paused = false;
                    self.save(&st)?;
                }
                // A fork that took a standby is already running: the token the
                // Space starts with reaches it now.
                if let Some(t) = TOKEN_VARS.iter().find_map(|k| spec.env.get(*k))
                    && st.token.as_deref() != Some(t.as_str())
                {
                    st.token = Some(t.clone());
                    let id = self.identity(&st)?;
                    self.agent(&st.name)
                        .request(&Request::Identity(id), Duration::from_secs(10))
                        .await?;
                    self.save(&st)?;
                }
                return Ok(self.instance(&st));
            }
            // Ports and probes asked for now apply from this boot on.
            for p in &spec.ports {
                if !st.ports.contains(p) {
                    st.ports.push(*p);
                }
            }
            if !spec.probes.is_empty() {
                st.probes = spec.probes.clone();
            }
            if let Some(t) = TOKEN_VARS.iter().find_map(|k| spec.env.get(*k)) {
                st.token = Some(t.clone());
            }
            // A kept policy wins (`set_egress` changed it since).
            if st.egress.is_none() && !spec.egress.is_empty() {
                st.egress = Some(spec.egress.clone());
            }
            // Network settings too (one from before them takes the spec's).
            if st.network.is_none() {
                st.network = spec.network.clone();
            }
            self.kill(&mut st).await?;
            let _vcpus = self.reserve_vcpus(st.cpus)?;
            if let Err(e) = self.boot(&mut st, false, spec.ready_timeout).await {
                let _ = self.kill(&mut st).await;
                let _ = self.save(&st);
                return Err(e);
            }
            return Ok(self.instance(&st));
        }
        let reference = match &spec.image {
            ImageSource::Oci { reference } => reference.clone(),
            ImageSource::Existing => return Err(VmmError::NotFound(spec.name.clone())),
            ImageSource::Disk { .. } => {
                return Err(VmmError::invalid(
                    "a microVM boots an OCI rootfs image, not a disk file (use --kind vm)",
                ));
            }
        };
        let creds = spec.bound_registry_auth();
        let (base, run) = self
            .ensure_rootfs(
                &reference,
                creds.as_ref(),
                self.base_format(),
                spec.inject_spacesd.as_deref(),
            )
            .await?;
        let (boot, token) = Self::workload(spec, &run)?;
        let mut st = VmState {
            name: spec.name.clone(),
            kind: EntryKind::Instance,
            image: reference.clone(),
            base,
            base_format: self.base_format(),
            cpus: spec.cpus.max(1),
            memory_mb: spec.memory_mb.max(256),
            disk_gb: spec.disk_size_gb.unwrap_or(DEFAULT_DISK_GB).max(1),
            ports: spec.ports.clone(),
            host_ports: BTreeMap::new(),
            boot,
            token,
            probes: spec.probes.clone(),
            restrict_network: spec.restrict_network,
            egress: (!spec.egress.is_empty()).then(|| spec.egress.clone()),
            network: spec.network.clone(),
            pasta_pid: None,
            net_process_id: None,
            fc_pid: None,
            fc_process_id: None,
            sock_id: None,
            agent_port: None,
            agent_key: None,
            qmp_sock: None,
            paused: false,
            restore_from: None,
            source: Some(reference),
            labels: spec.labels.clone(),
            last_start: None,
            pool_member: false,
            mem_base: None,
            standby_of: None,
            standby_ready: false,
            created_at: host::now_secs(),
        };
        let _vcpus = self.reserve_vcpus(st.cpus)?;
        let dir = self.dir(&st.name);
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match std::fs::create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(VmmError::AlreadyExists(spec.name.clone()));
            }
            Err(e) => return Err(e.into()),
        }
        st.pool_member = spec.pool_member;
        let result = async {
            // Its tree (the start spec's), recorded only after atomic `create_dir`.
            crate::tree::assign(&tree_key(&spec.name), spec.tree.as_deref())?;
            self.save(&st)?;
            self.boot(&mut st, true, spec.ready_timeout).await?;
            if st.pool_member {
                // A member waits paused: no CPU, and no memory beyond the
                // pages its restore touched (the rest is the golden
                // snapshot's file, shared by every member in the page cache).
                self.ctl(&st.name).pause().await?;
                st.paused = true;
                self.save(&st)?;
            }
            Ok(())
        }
        .await;
        if let Err(e) = result {
            if self.kill(&mut st).await.is_err() {
                // It may still run on these files.
                let _ = self.save(&st);
                return Err(e);
            }
            // Keep the console for `why did it fail`.
            let logs = self.cfg.root.join("logs");
            let kept = logs.join(format!("{}.log", st.name));
            let saved = std::fs::create_dir_all(&logs).is_ok()
                && std::fs::rename(dir.join("console.log"), &kept).is_ok();
            let _ = std::fs::remove_dir_all(&dir);
            return Err(if saved {
                VmmError::other(format!("{e} (console: {})", kept.display()))
            } else {
                e
            });
        }
        Ok(self.instance(&st))
    }

    async fn stop(&self, name: &str) -> Result<()> {
        let lock = self.lock_for(name);
        let _g = lock.lock().await;
        let mut st = self.load(name)?;
        if self.running(&st) {
            let api = self.ctl(name);
            if st.paused {
                let _ = api.resume().await;
            }
            let grace = self.cfg.graceful_stop;
            let _ = self
                .agent(name)
                .request(
                    &Request::Shutdown {
                        grace_secs: grace.as_secs(),
                    },
                    Duration::from_secs(3),
                )
                .await;
            if !self.wait_exit(&st, grace + Duration::from_secs(5)).await {
                tracing::warn!(name, "microVM did not power off; killing it");
            }
        }
        self.kill(&mut st).await?;
        self.save(&st)
    }

    async fn suspend(&self, name: &str) -> Result<()> {
        let lock = self.lock_for(name);
        let _g = lock.lock().await;
        let mut st = self.load(name)?;
        if !self.running(&st) {
            return Err(VmmError::invalid(format!("{name} is not running")));
        }
        if !st.paused {
            self.ctl(name).pause().await?;
            st.paused = true;
            self.save(&st)?;
        }
        Ok(())
    }

    async fn resume(&self, name: &str) -> Result<Instance> {
        {
            let lock = self.lock_for(name);
            let _g = lock.lock().await;
            let mut st = self.load(name)?;
            if self.running(&st) {
                if st.paused {
                    self.ctl(name).resume().await?;
                    st.paused = false;
                    self.save(&st)?;
                }
                return Ok(self.instance(&st));
            }
        }
        // Stopped: boot it again.
        self.start(&StartSpec::new(name, ImageSource::Existing))
            .await
    }

    async fn claim(
        &self,
        member: &str,
        new_name: &str,
        identity: &ClaimIdentity,
    ) -> Result<Instance> {
        validate_name(new_name)?;
        // Both names locked, in a fixed order.
        let mut names = [member, new_name];
        names.sort_unstable();
        let first = self.lock_for(names[0]);
        let _g1 = first.lock().await;
        let second = (names[0] != names[1]).then(|| self.lock_for(names[1]));
        let _g2 = match &second {
            Some(l) => Some(l.lock().await),
            None => None,
        };
        let mut st = self.load(member)?;
        if st.kind != EntryKind::Instance || !st.pool_member || !self.running(&st) {
            return Err(VmmError::invalid(format!(
                "{member} is not a running warm-pool member"
            )));
        }
        if member != new_name {
            if self.dir(new_name).exists() {
                return Err(VmmError::AlreadyExists(new_name.into()));
            }
            let (from, to) = (self.dir(member), self.dir(new_name));
            crate::tree::rename(&tree_key(member), &tree_key(new_name), &to, || {
                if self.cfg.vmm == Vmm::Qemu {
                    // Windows refuses to rename a directory whose files QEMU holds open:
                    // the VM's files get a second name in the new directory (hard
                    // links), and the member's directory is retired (cleaned once
                    // the VM is gone).
                    std::fs::create_dir_all(&to)?;
                    for f in ["scratch.ext4", "console.log", "qemu.log"] {
                        if from.join(f).exists() {
                            std::fs::hard_link(from.join(f), to.join(f))?;
                        }
                    }
                    let _ = std::fs::remove_file(from.join("state.json"));
                    let _ = std::fs::write(from.join("retired"), b"claimed");
                } else {
                    // The VMM's working directory, sockets and console move with
                    // the directory: it keeps running under its new name.
                    std::fs::rename(&from, &to)?;
                }
                Ok(())
            })?;
            st.name = new_name.to_string();
            if let Some(b) = &mut st.mem_base
                && let Ok(rest) = b.path.strip_prefix(self.dir(member))
            {
                b.path = self.dir(new_name).join(rest);
            }
        }
        st.pool_member = false;
        if let Some(cid) = identity.create_id.as_deref().filter(|v| !v.is_empty()) {
            st.labels.insert(LABEL_CREATE.into(), cid.to_string());
        } else {
            st.labels.remove(LABEL_CREATE);
        }
        if identity.token.is_some() {
            st.token = identity.token.clone();
        }
        self.save(&st)?;
        let bound = async {
            let api = self.ctl(&st.name);
            if st.paused {
                api.resume().await?;
                st.paused = false;
            }
            // Its own token, hostname, clock, entropy and machine id. The
            // guest's address is the same in every VM (each has its own
            // network namespace), so there is no lease to renew.
            let mut id = self.identity(&st)?;
            if let Some(h) = identity.hostname.clone().filter(|h| !h.trim().is_empty()) {
                id.hostname = Some(h);
            }
            self.agent(&st.name)
                .request(&Request::Identity(id), Duration::from_secs(10))
                .await?;
            self.save(&st)
        }
        .await;
        if let Err(e) = bound {
            // Never hand out a member that may still hold another identity.
            let _ = self.kill(&mut st).await;
            let _ = self.save(&st);
            return Err(e);
        }
        Ok(self.instance(&st))
    }

    async fn fork(&self, source: &str, new_name: &str) -> Result<()> {
        validate_name(new_name)?;
        if self.dir(new_name).join("state.json").exists() {
            return Err(VmmError::AlreadyExists(new_name.into()));
        }
        // It names the directory of a checkpoint or a VM.
        validate_name(source).map_err(|_| VmmError::NotFound(source.into()))?;
        let new_dir = self.dir(new_name);
        let ckpt = self.checkpoint_dir(source);
        if ckpt.join("meta.json").is_file() {
            // Until the fork is saved (it then counts as a user of the
            // checkpoint) or has its own copy of the disk.
            let _held = self.hold_checkpoint(source).await?;
            let meta = match std::fs::read(ckpt.join("meta.json")) {
                Ok(m) => m,
                // Deleted while this waited.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(VmmError::NotFound(source.into()));
                }
                Err(e) => return Err(e.into()),
            };
            let meta: SnapshotMeta = serde_json::from_slice(&meta)?;
            if !meta.memory && self.standby_limit() > 0 {
                // A standby of this checkpoint (booted from its disk and
                // paused) becomes the fork: it is running when `start` looks.
                let taken = self.take_standby(source, new_name).await.is_some();
                self.spawn_standby(source, true);
                if taken {
                    return Ok(());
                }
            }
            let mut st = self.new_state(new_name, &meta);
            let made = NewDir::create(&new_dir, new_name)?;
            if meta.memory {
                st.restore_from = Some(ckpt.clone());
            } else {
                self.copy_scratch(&ckpt.join("scratch.ext4"), &new_dir.join("scratch.ext4"))
                    .await?;
            }
            self.save(&st)?;
            made.keep();
            return Ok(());
        }
        let owner: Owner = Arc::new(self.lock_for(source).lock_owned().await);
        let src = self.load(source)?;
        let made = NewDir::create(&new_dir, new_name)?;
        match src.kind {
            EntryKind::Base => {
                let meta = self.meta_of(&src, source, false);
                let st = self.new_state(new_name, &meta);
                self.fresh_scratch(&new_dir.join("scratch.ext4"), st.disk_gb)
                    .await?;
                self.save(&st)
            }
            EntryKind::Instance if self.running(&src) && self.cfg.vmm == Vmm::Qemu => {
                // No memory to save under WHPX: the fork gets the disk and boots.
                let snap = new_dir.join("snap");
                self.snapshot_to_qemu(&src, &snap, source, Some(owner.clone()))
                    .await?;
                let (from, to) = (snap.join("scratch.ext4"), new_dir.join("scratch.ext4"));
                blocking(move || Ok(host::publish_file(&from, &to)?)).await?;
                let _ = std::fs::remove_dir_all(&snap);
                let st = self.new_state(new_name, &self.meta_of(&src, source, false));
                self.save(&st)
            }
            EntryKind::Instance if self.running(&src) => {
                let snap = new_dir.join("snap");
                self.snapshot_vm(src.clone(), &snap, source, owner.clone())
                    .await?;
                // No token of the source's: the fork gets its own when
                // it starts, and until then none opens it.
                let mut st = self.new_state(new_name, &self.meta_of(&src, source, true));
                st.restore_from = Some(snap);
                self.save(&st)
            }
            EntryKind::Instance => {
                self.copy_scratch(
                    &self.dir(source).join("scratch.ext4"),
                    &new_dir.join("scratch.ext4"),
                )
                .await?;
                let st = self.new_state(new_name, &self.meta_of(&src, source, false));
                self.save(&st)
            }
        }?;
        made.keep();
        Ok(())
    }

    /// In the VM's network namespace: at once while it runs (the chain is
    /// refilled, `nsenter` into pasta's user and network namespaces), at
    /// its next boot otherwise.
    async fn set_egress(
        &self,
        name: &str,
        policy: &crate::egress::EgressPolicy,
    ) -> Result<crate::egress::Enforcement> {
        crate::egress::check(self.cfg.vmm.backend(), policy)?;
        let lock = self.lock_for(name);
        let _g = lock.lock().await;
        let mut st = self.load(name)?;
        if st.kind != EntryKind::Instance {
            return Err(VmmError::invalid(format!("{name} is not a VM")));
        }
        // The lists are its network settings' own lists too.
        let network = crate::network::NetworkSettings::with_lists(st.network.clone(), policy);
        let candidate = VmState {
            egress: Some(policy.clone()),
            network: Some(network.clone()),
            ..st.clone()
        };
        let (rules, domains) = if self.cfg.vmm == Vmm::Vz {
            vz_rules(&candidate)?
        } else {
            (fc_rules(&candidate)?, Default::default())
        };
        if self.cfg.vmm == Vmm::Vz {
            // The gateway reloads its rules file (at once while the VM
            // runs; it is read at the next start otherwise). A VM without
            // network has no gateway and gets none.
            if !st.restrict_network {
                crate::netgw::write_rules_named(&self.dir(name), &rules, &domains)?;
            }
        } else if self.running(&st) {
            let pid = st
                .fc_pid
                .ok_or_else(|| VmmError::other(format!("{name}: no firecracker process")))?;
            crate::egress::ns_apply(
                pid,
                &crate::egress::ns_script(&rules, crate::egress::NsHook::Tap(TAP), None),
            )
            .await?;
        }
        st.egress = Some(policy.clone());
        st.network = Some(network);
        self.save(&st)?;
        Ok(crate::egress::Enforcement::Host)
    }

    async fn egress(&self, name: &str) -> Result<crate::egress::EgressPolicy> {
        Ok(self.load(name)?.egress.unwrap_or_default())
    }

    /// Kept with the VM. A running Firecracker VM's namespace rules are
    /// refilled at once (its localhost ports change at its next start); a
    /// Vz microVM gets them at its next start.
    async fn network_events(&self, name: &str) -> Result<Vec<crate::egress::NetworkEvent>> {
        let st = self.load(name)?;
        if self.cfg.vmm == Vmm::Vz {
            // Behind the gateway, which logs every refused connection.
            return Ok(crate::netgw::read_events(&self.dir(name)));
        }
        let Some(pid) = st.fc_pid.filter(|_| self.running(&st)) else {
            return Ok(vec![]);
        };
        let labels = crate::egress::ns_drop_labels(&fc_rules(&st)?, false, None);
        let counts = crate::egress::ns_counters(pid).await?;
        // Plus what the tree relay refused (an address outside its tree).
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let mut events =
            crate::egress::stamp_counted(name, crate::egress::drop_events(&labels, &counts), now);
        events.extend(crate::netgw::read_events(&self.dir(name)));
        Ok(crate::egress::merge_events(events))
    }

    async fn set_network(
        &self,
        name: &str,
        settings: &crate::network::NetworkSettings,
    ) -> Result<crate::network::Applied> {
        settings.validate()?;
        let lock = self.lock_for(name);
        let _g = lock.lock().await;
        let mut st = self.load(name)?;
        if st.kind != EntryKind::Instance {
            return Err(VmmError::invalid(format!("{name} is not a VM")));
        }
        let ports_change = crate::network::vm_localhost_ports(st.network.as_ref()).ok()
            != crate::network::vm_localhost_ports(Some(settings)).ok();
        st.network = Some(settings.clone());
        st.egress = Some(settings.custom.split_domains().0);
        if self.running(&st) {
            // Whether its tree may still connect to it.
            crate::tree::set_ingress(
                &tree_key(name),
                crate::tree::ingress_for(st.network.as_ref(), st.restrict_network),
            )?;
        }
        let applied = if self.cfg.vmm == Vmm::Firecracker && self.running(&st) {
            let pid = st
                .fc_pid
                .ok_or_else(|| VmmError::other(format!("{name}: no firecracker process")))?;
            crate::egress::ns_apply(
                pid,
                &crate::egress::ns_script(&fc_rules(&st)?, crate::egress::NsHook::Tap(TAP), None),
            )
            .await?;
            if ports_change {
                crate::network::Applied::NextStart
            } else {
                crate::network::Applied::Now
            }
        } else if self.cfg.vmm == Vmm::Vz && !st.restrict_network {
            // The gateway reloads its rules file at once (closing the
            // connections they now refuse); a stopped VM reads it at its
            // next start. "none" takes the NIC away at the next start.
            let (rules, domains) = vz_rules(&st)?;
            crate::netgw::write_rules_named(&self.dir(name), &rules, &domains)?;
            if self.running(&st) && settings.preset != crate::network::NetworkPreset::None {
                crate::network::Applied::Now
            } else {
                crate::network::Applied::NextStart
            }
        } else {
            crate::network::Applied::NextStart
        };
        self.save(&st)?;
        Ok(applied)
    }

    async fn checkpoint(&self, name: &str, checkpoint: &str) -> Result<CheckpointInfo> {
        validate_name(checkpoint)?;
        let target = self.checkpoint_dir(checkpoint);
        // The name is this call's before anything is written, whichever VM
        // or process another checkpoint of that name comes from.
        let _reserved = self
            .reserve_checkpoint(checkpoint)?
            .filter(|_| !target.join("meta.json").is_file())
            .ok_or_else(|| VmmError::AlreadyExists(checkpoint.into()))?;
        publish::sweep(target.parent().unwrap_or(&self.cfg.root));
        let owner: Owner = Arc::new(self.lock_for(name).lock_owned().await);
        let st = self.load(name)?;
        if st.kind != EntryKind::Instance {
            return Err(VmmError::invalid(format!("{name} is a base, not a VM")));
        }
        let published = if self.running(&st) && self.cfg.vmm == Vmm::Qemu {
            self.snapshot_to_qemu(&st, &target, checkpoint, Some(owner.clone()))
                .await?
        } else if self.running(&st) {
            self.snapshot_vm(st, &target, checkpoint, owner.clone())
                .await?
        } else {
            let staged = Staged::dir(&target)?;
            self.clone_scratch(
                &self.dir(name).join("scratch.ext4"),
                &staged.path().join("scratch.ext4"),
            )
            .await?;
            std::fs::write(
                staged.path().join("meta.json"),
                serde_json::to_vec_pretty(&self.meta_of(&st, checkpoint, false))?,
            )?;
            publish_snapshot(staged, &target).await?
        };
        if !published {
            // An older cua, which reserves no names, finished one meanwhile.
            return Err(VmmError::AlreadyExists(checkpoint.into()));
        }
        self.spawn_standby(checkpoint, false);
        Ok(CheckpointInfo::now(
            checkpoint,
            self.cfg.vmm.backend(),
            Some(name.into()),
        ))
    }

    async fn delete_checkpoint(&self, checkpoint: &str) -> Result<()> {
        validate_name(checkpoint)?;
        let d = self.checkpoint_dir(checkpoint);
        if !d.exists() {
            return Err(VmmError::NotFound(checkpoint.into()));
        }
        let _reserved = self.reserve_checkpoint(checkpoint)?.ok_or_else(|| {
            VmmError::invalid(format!(
                "checkpoint {checkpoint} is being saved, forked or deleted; try again when that \
                 is done"
            ))
        })?;
        // A fork made but not started yet has no disk or memory but this one's.
        if let Some(f) = self
            .all_states()
            .into_iter()
            .find(|s| s.restore_from.as_ref() == Some(&d))
        {
            return Err(VmmError::invalid(format!(
                "checkpoint '{checkpoint}' is still needed by fork '{}', which has not started \
                 yet; start or delete it first",
                f.name
            )));
        }
        if self.read_meta(&d).is_some_and(|m| m.pinned) {
            return Err(VmmError::invalid(format!(
                "checkpoint {checkpoint} is pinned (a fork source to keep); unpin it first"
            )));
        }
        // Running forks keep the memory file they mapped (or, under
        // cua-vz, the memory they restored).
        std::fs::remove_dir_all(d)?;
        self.reap_standbys().await;
        Ok(())
    }

    async fn pin_checkpoint(&self, checkpoint: &str, pinned: bool) -> Result<()> {
        MicroVmRuntime::pin_checkpoint(self, checkpoint, pinned)
    }

    async fn list(&self) -> Result<Vec<InstanceSummary>> {
        Ok(self
            .all_states()
            .into_iter()
            .filter(|s| s.kind == EntryKind::Instance && s.standby_of.is_none())
            .map(|s| InstanceSummary {
                status: self.status_of(&s),
                name: s.name,
                backend: self.cfg.vmm.backend(),
            })
            .collect())
    }

    async fn status(&self, name: &str) -> Result<Status> {
        let st = self.load(name)?;
        Ok(self.status_of(&st))
    }

    async fn delete(&self, name: &str) -> Result<()> {
        let lock = self.lock_for(name);
        let _g = lock.lock().await;
        let st = self.load(name)?;
        self.delete_locked(name, st).await
    }

    async fn delete_if_owned(&self, name: &str, create_id: &str) -> Result<DeleteOwned> {
        if create_id.is_empty() {
            return Ok(DeleteOwned::NotOwned);
        }
        let lock = self.lock_for(name);
        let _g = lock.lock().await;
        let st = match self.load(name) {
            Ok(st) => st,
            Err(VmmError::NotFound(_)) => return Ok(DeleteOwned::NotFound),
            Err(e) => return Err(e),
        };
        if st.labels.get(LABEL_CREATE).map(String::as_str) != Some(create_id) {
            return Ok(DeleteOwned::NotOwned);
        }
        self.delete_locked(name, st).await?;
        Ok(DeleteOwned::Deleted)
    }

    async fn endpoints(&self, name: &str) -> Result<Endpoints> {
        let st = self.load(name)?;
        Ok(self.endpoints_of(&st))
    }

    async fn guest_tcp_listening(&self, name: &str, guest_port: u16) -> Result<Option<bool>> {
        let st = self.load(name)?;
        if !self.running(&st) || st.paused {
            return Ok(Some(false));
        }
        Ok(self.agent(name).listening(guest_port).await.ok())
    }

    async fn guest_exec(&self, name: &str) -> Result<Option<Arc<dyn GuestExec>>> {
        self.load(name)?;
        Ok(Some(Arc::new(VsockExec {
            agent: self.agent(name),
        })))
    }
}

impl MicroVmRuntime {
    fn read_meta(&self, dir: &Path) -> Option<SnapshotMeta> {
        serde_json::from_slice(&std::fs::read(dir.join("meta.json")).ok()?).ok()
    }

    /// Pins (`pinned`) or unpins checkpoint `checkpoint`: a pinned one is a
    /// fork source to keep, which [`Runtime::delete_checkpoint`] refuses
    /// until it is unpinned.
    pub fn pin_checkpoint(&self, checkpoint: &str, pinned: bool) -> Result<()> {
        validate_name(checkpoint)?;
        let d = self.checkpoint_dir(checkpoint);
        let mut meta = self
            .read_meta(&d)
            .ok_or_else(|| VmmError::NotFound(checkpoint.into()))?;
        meta.pinned = pinned;
        host::write_durable(&d.join("meta.json"), &serde_json::to_vec_pretty(&meta)?)?;
        Ok(())
    }
}

/// Checkpoints stored by the microVM backend (name, source, has memory).
pub fn list_checkpoints(rt: &MicroVmRuntime) -> Vec<SnapshotMeta> {
    let Ok(rd) = std::fs::read_dir(rt.cfg.root.join("checkpoints")) else {
        return vec![];
    };
    rd.flatten()
        // Hidden: one still being written.
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .filter_map(|e| std::fs::read(e.path().join("meta.json")).ok())
        .filter_map(|b| serde_json::from_slice(&b).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run() -> crate::runtime::OciRunConfig {
        crate::runtime::OciRunConfig {
            entrypoint: vec![],
            cmd: vec!["/opt/cua/desktop/entrypoint.sh".into()],
            env: vec!["PATH=/usr/bin:/bin".into(), "DISPLAY=:1".into()],
            working_dir: None,
            user: None,
        }
    }

    #[test]
    fn the_token_leaves_the_environment_for_the_token_file() {
        let spec = StartSpec::new("s", ImageSource::oci("x"))
            .env("CUA_ENV_TOKEN", "tok")
            .env("DISPLAY", ":2");
        let (boot, token) = MicroVmRuntime::workload(&spec, &run()).unwrap();
        assert_eq!(token.as_deref(), Some("tok"));
        assert_eq!(boot.argv, ["/opt/cua/desktop/entrypoint.sh"]);
        assert!(
            boot.env
                .iter()
                .all(|(k, _)| !TOKEN_VARS.contains(&k.as_str()))
        );
        assert!(
            boot.env.contains(&("DISPLAY".into(), ":2".into())),
            "the spec wins"
        );
        assert!(
            boot.env
                .contains(&("CUA_ENV_AWAIT_TOKEN_FILE".into(), "1".into()))
        );
        let plain = StartSpec::new("s", ImageSource::oci("x")).command(["/bin/sleep", "1"]);
        let (boot, token) = MicroVmRuntime::workload(&plain, &run()).unwrap();
        assert!(token.is_none());
        assert_eq!(boot.argv, ["/bin/sleep", "1"]);
        assert!(
            boot.env
                .iter()
                .all(|(k, _)| k != "CUA_ENV_AWAIT_TOKEN_FILE")
        );
        let none = crate::runtime::OciRunConfig::default();
        assert!(
            MicroVmRuntime::workload(&StartSpec::new("s", ImageSource::oci("x")), &none).is_err()
        );
    }

    #[test]
    fn an_injected_spacesd_runs_the_images_command_under_the_supervisor() {
        let image = crate::runtime::OciRunConfig {
            entrypoint: vec!["docker-entrypoint.sh".into()],
            cmd: vec!["node".into()],
            env: vec!["PATH=/usr/bin".into()],
            working_dir: Some("/app".into()),
            user: Some("node".into()),
        };
        let mut spec = StartSpec::new("s", ImageSource::oci("node:20")).env("CUA_ENV_TOKEN", "tok");
        spec.inject_spacesd = Some("/host/cua-spacesd-linux-aarch64".into());
        let (boot, token) = MicroVmRuntime::workload(&spec, &image).unwrap();
        assert_eq!(token.as_deref(), Some("tok"));
        assert_eq!(&boot.argv[..2], [crate::inject::GUEST_PATH, "supervise"]);
        assert_eq!(
            &boot.argv[boot.argv.len() - 3..],
            ["--", "docker-entrypoint.sh", "node"]
        );
        assert!(boot.argv.windows(2).any(|w| w == ["--user", "node"]));
        assert_eq!(
            boot.user, None,
            "the supervisor starts as root and drops itself"
        );
        assert_eq!(boot.workdir.as_deref(), Some("/app"));
        assert!(
            boot.env
                .iter()
                .all(|(k, _)| !TOKEN_VARS.contains(&k.as_str()))
        );
        // The Space's own command is served too, and ends the Space.
        let mut own = StartSpec::new("s", ImageSource::oci("node:20")).command(["sleep", "5"]);
        own.inject_spacesd = spec.inject_spacesd.clone();
        let (boot, _) = MicroVmRuntime::workload(&own, &image).unwrap();
        assert!(boot.argv.windows(2).any(|w| w == ["--on-exit", "exit"]));
        assert_eq!(&boot.argv[boot.argv.len() - 3..], ["--", "sleep", "5"]);
        // An image with no command at all still serves.
        let none = crate::runtime::OciRunConfig::default();
        let (boot, _) = MicroVmRuntime::workload(&spec, &none).unwrap();
        assert_eq!(boot.argv.last().map(String::as_str), Some("serve"));
    }

    #[test]
    fn the_namespace_script_forwards_ports_and_nats_egress() {
        let none = crate::egress::Rules::default();
        let s = net_script(&[3211, 8080], false, true, &none, &[]);
        assert!(s.contains("--dport 3211 -j DNAT --to-destination 172.16.0.2:3211"));
        assert!(s.contains("--dport 8080 -j DNAT"));
        assert!(s.contains("-s 172.16.0.2/32 ! -d 172.16.0.1/30 -j MASQUERADE"));
        assert!(s.contains("--config-file vm.json"));
        assert!(!s.contains("-j DROP\n-A INPUT -s"), "no restriction");
        assert!(s.contains("-A INPUT -m conntrack --ctstate INVALID -j DROP"));
        assert!(s.contains("nf_conntrack_tcp_be_liberal"));
        // The console's bound runs beside firecracker, in its namespace.
        let guard = console::guard(console::MAX_BYTES, console::GUARD_SECS);
        assert!(s.find(&guard).unwrap() < s.find("\nexec ").unwrap(), "{s}");
        // The egress chain and its jumps are always there (empty without
        // a policy), so a policy set later only refills the chain.
        assert!(s.contains(":CUA_EGRESS - [0:0]\n"), "{s}");
        assert!(s.contains("-A FORWARD -i tap0 -j CUA_EGRESS\n-A INPUT -i tap0 -j CUA_EGRESS\n"));
        assert!(!s.contains("-A CUA_EGRESS"), "{s}");
        let r = net_script(&[], true, false, &none, &[]);
        assert!(!r.contains("-s 172.16.0.2/32 ! -d"), "no egress NAT");
        assert!(r.contains("-A FORWARD -s 172.16.0.2/32 -j DROP"));
        // network=none drops before the egress chain could accept.
        assert!(
            r.find("-A FORWARD -s 172.16.0.2/32 -j DROP").unwrap()
                < r.find("-A FORWARD -i tap0 -j CUA_EGRESS").unwrap()
        );
        // A policy is in the chain before firecracker runs (the first
        // instruction of the guest), judged by the original destination.
        let p = crate::egress::EgressPolicy {
            allow: vec!["1.1.1.1".into()],
            deny: vec!["all".into()],
        };
        let e = net_script(&[3211], false, true, &p.parse().unwrap(), &[]);
        assert!(
            e.contains("-A CUA_EGRESS -m conntrack --ctdir REPLY -j ACCEPT"),
            "{e}"
        );
        assert!(
            e.contains("-A CUA_EGRESS -m conntrack --ctorigdst 1.1.1.1/32 -j ACCEPT"),
            "{e}"
        );
        assert!(
            e.contains("-A CUA_EGRESS -m conntrack --ctorigdst 0.0.0.0/0 -j DROP"),
            "{e}"
        );
        assert!(e.find("CUA_EGRESS").unwrap() < e.find("exec \"$CUA_FIRECRACKER_BIN\"").unwrap());
        assert!(!r.contains("--config-file"));
        assert!(r.contains("exec \"$CUA_FIRECRACKER_BIN\" --api-sock api.sock\n"));
    }

    #[test]
    fn the_secure_default_closes_the_host_and_keeps_dns_through_the_gateway() {
        let mut ctx = fc_context();
        ctx.host_addrs = vec!["10.0.1.5".parse().unwrap()];
        ctx.daemon_ports = vec![4100];
        let mut lh =
            crate::network::NetworkSettings::preset(crate::network::NetworkPreset::Localhost);
        lh.localhost_ports = vec![5432];
        let rules = crate::network::compile_mode(&lh, &ctx, crate::network::Mode::Secure).unwrap();
        let s = net_script(&[3211], false, true, &rules, &[5432]);
        // DNS to the gateway is open; the gateway otherwise is closed, but
        // for the localhost port, which goes to the host's loopback.
        assert!(
            s.contains(
                "-p udp -m conntrack --ctorigdst 172.16.0.1/32 --ctorigdstport 53 -j ACCEPT"
            ),
            "{s}"
        );
        assert!(
            s.contains(
                "-p tcp -m conntrack --ctorigdst 172.16.0.1/32 --ctorigdstport 5432 -j ACCEPT"
            ),
            "{s}"
        );
        assert!(s.contains("--ctorigdst 172.16.0.1/32 -j DROP"), "{s}");
        assert!(
            s.contains("-A PREROUTING -d 172.16.0.1/32 -p tcp --dport 5432 -j DNAT --to-destination 127.0.0.1:5432"),
            "{s}"
        );
        // The host's own address and every namespace-local one are closed.
        assert!(s.contains("--ctorigdst 10.0.1.5/32 -j DROP"), "{s}");
        assert!(
            s.contains("-m addrtype --dst-type LOCAL -m conntrack ! --ctstate DNAT -j DROP"),
            "{s}"
        );
        assert!(s.contains("--ctorigdst 169.254.169.254/32 -j DROP"), "{s}");
    }

    #[test]
    fn the_namespace_sends_the_tree_to_its_relay() {
        crate::tree::force_enabled_in_this_test();
        // The tree range is the VM's tree: its rules judge a member's
        // address (an explicit deny first, then the tree's allow).
        let ctx = fc_context();
        let mut s = crate::network::NetworkSettings::preset(crate::network::NetworkPreset::Custom);
        s.custom_base = crate::network::NetworkPreset::Internet;
        s.custom.deny = vec!["198.19.0.7".into()];
        let rules = crate::network::compile_mode(&s, &ctx, crate::network::Mode::Secure).unwrap();
        assert!(!rules.allows("198.19.0.7".parse().unwrap()));
        assert!(rules.allows("198.19.0.8".parse().unwrap()));
        let none = crate::network::compile_mode(
            &crate::network::NetworkSettings::none(),
            &ctx,
            crate::network::Mode::Secure,
        )
        .unwrap();
        assert!(
            !none.allows("198.19.0.8".parse().unwrap()),
            "none reaches no member"
        );
        let script = net_script(&[], false, true, &rules, &[]);
        // TCP to the range goes to the relay, which starts before the VM.
        assert!(
            script.contains(
                "-A PREROUTING -i tap0 -d 198.19.0.0/16 -p tcp -j REDIRECT --to-ports 41919"
            ),
            "{script}"
        );
        // Anything else to the range stops before the rules could accept it.
        assert!(
            script
                .find("-A FORWARD -i tap0 -d 198.19.0.0/16 -j DROP")
                .unwrap()
                < script.find("-A FORWARD -i tap0 -j CUA_EGRESS").unwrap()
        );
        assert!(
            script.find("-tree-relay tree-relay.json").unwrap()
                < script.find("exec \"$CUA_FIRECRACKER_BIN\"").unwrap()
        );
        // A redirected connection is judged by where the guest sent it.
        assert!(
            script.contains("--ctorigdst 198.19.0.7/32 -j DROP"),
            "{script}"
        );
        assert!(
            script.contains("--ctorigdst 198.19.0.0/16 -j ACCEPT"),
            "{script}"
        );
    }

    #[test]
    fn busy_time_comes_from_proc_stat() {
        let s = "cpu  100 5 50 1000 20 3 2 0 0 0\ncpu0 1 2 3 4\n";
        assert_eq!(cpu_jiffies(s), Some((160, 1180)));
        assert_eq!(cpu_jiffies("intr 1 2"), None);
    }

    fn saved_state(rt: &MicroVmRuntime, name: &str) -> VmState {
        let meta = SnapshotMeta {
            name: "c".into(),
            source: None,
            image: "img".into(),
            base: "abc".into(),
            base_format: BaseFormat::Squashfs,
            cpus: 1,
            memory_mb: 512,
            disk_gb: 1,
            ports: vec![],
            boot: Default::default(),
            probes: vec![],
            restrict_network: false,
            egress: None,
            network: None,
            memory: false,
            created_at: 0,
            pinned: false,
        };
        rt.new_state(name, &meta)
    }

    /// Each identity has its own entropy and machine id, from the system's
    /// generator.
    #[test]
    fn every_identity_is_its_own() {
        let d = tempfile::tempdir().unwrap();
        let rt = MicroVmRuntime::new(MicroVmConfig {
            root: d.path().to_path_buf(),
            ..Default::default()
        });
        let st = saved_state(&rt, "vm");
        let (a, b) = (rt.identity(&st).unwrap(), rt.identity(&st).unwrap());
        assert_eq!(a.entropy.as_ref().unwrap().len(), 128);
        assert_eq!(a.machine_id.as_ref().unwrap().len(), 32);
        assert_ne!(a.entropy, b.entropy);
        assert_ne!(a.machine_id, b.machine_id);
    }

    /// The guest writes these numbers: none may overflow the host's sums.
    #[test]
    fn nonsense_cpu_times_are_never_quiet() {
        let max = u64::MAX;
        assert_eq!(cpu_jiffies(&format!("cpu  {max} 1 0 0 0")), None);
        assert_eq!(cpu_jiffies(&format!("cpu  0 0 0 {max} 1")), None);
        assert!(is_quiet((10, 100), (11, 200)));
        assert!(!is_quiet((10, 100), (90, 200)));
        assert!(!is_quiet((10, 100), (10, 100)));
        assert!(!is_quiet((10, 100), (0, 200)));
        assert!(!is_quiet((10, 200), (10, 100)));
    }

    /// An image whose shell never ends holds a create no longer than the
    /// wait's own limit.
    #[tokio::test]
    async fn a_guest_that_never_answers_does_not_hold_up_its_create() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let _silent = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((s, _)) = l.accept().await {
                held.push(s);
            }
        });
        let d = tempfile::tempdir().unwrap();
        let rt = MicroVmRuntime::new(MicroVmConfig {
            root: d.path().join("root"),
            vmm: Vmm::Qemu,
            ..Default::default()
        });
        let mut st = saved_state(&rt, "vm");
        st.agent_port = Some(port);
        st.agent_key = Some("k".into());
        rt.save(&st).unwrap();
        let settled = tokio::time::timeout(
            Duration::from_secs(10),
            rt.quiesce(&st, Duration::from_millis(200)),
        )
        .await
        .expect("the wait ends by itself");
        assert!(!settled);
    }

    /// Guests' memory, disks and boot environment are below the root.
    #[cfg(unix)]
    #[test]
    fn the_state_root_is_for_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        let rt = MicroVmRuntime::new(MicroVmConfig {
            root: root.clone(),
            ..Default::default()
        });
        rt.save(&saved_state(&rt, "vm")).unwrap();
        let mode = std::fs::metadata(&root).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    /// QEMU's command line for a Windows microVM: WHPX only (never software
    /// emulation), the image then the scratch disk (the init mounts vda and vdb),
    /// the published ports and the init's link forwarded on loopback only.
    #[test]
    fn a_qemu_microvm_is_hardware_accelerated_and_forwards_loopback_only() {
        let ports: BTreeMap<u16, u16> = [(3211, 41000)].into();
        let args = qemu_args(&QemuLaunch {
            name: "a",
            cpus: 2,
            memory_mb: 1024,
            kernel: Path::new("k"),
            initrd: Path::new("i"),
            base: Path::new("base.sqfs"),
            scratch: Path::new("scratch.ext4"),
            console_sock: Path::new("c.sock"),
            ports: &ports,
            agent_host_port: 41001,
            agent_key: "kkk",
            no_network: false,
            qmp_sock: Path::new("q.sock"),
        });
        let line = args.join(" ");
        assert!(line.contains("-accel whpx"), "{line}");
        assert!(!line.contains("tcg"), "{line}");
        assert!(line.contains("-M q35"), "{line}");
        assert!(line.contains("hostfwd=tcp:127.0.0.1:41000-:3211"), "{line}");
        assert!(line.contains("hostfwd=tcp:127.0.0.1:41001-:3212"), "{line}");
        assert!(
            !line.contains("hostfwd=tcp::"),
            "no wildcard forwards: {line}"
        );
        assert!(!line.contains("restrict=on"), "{line}");
        // The console never goes to a file QEMU would grow without limit.
        assert!(
            line.contains(
                "socket,id=console,path=c.sock,server=on,wait=off -serial chardev:console"
            ),
            "{line}"
        );
        assert!(!line.contains("file:"), "{line}");
        let base = line.find("file=base.sqfs").unwrap();
        let scratch = line.find("file=scratch.ext4").unwrap();
        assert!(base < scratch, "the image is vda: {line}");
        assert!(line.contains("readonly=on"), "{line}");
        assert!(line.contains("cua.key=kkk") && line.contains("cua.agent=tcp:3212"));
        let none = qemu_args(&QemuLaunch {
            no_network: true,
            qmp_sock: Path::new("q.sock"),
            ..QemuLaunch {
                name: "a",
                cpus: 1,
                memory_mb: 1,
                kernel: Path::new("k"),
                initrd: Path::new("i"),
                base: Path::new("b"),
                scratch: Path::new("s"),
                console_sock: Path::new("c"),
                ports: &ports,
                agent_host_port: 1,
                agent_key: "k",
                no_network: false,
                qmp_sock: Path::new("q.sock"),
            }
        });
        assert!(none.join(" ").contains("restrict=on"));
        // At least 256 MiB, at least one CPU.
        assert!(none.join(" ").contains("-m 256") && none.join(" ").contains("-smp 1"));
    }

    #[test]
    fn a_windows_microvm_boot_line_has_pci_and_the_tcp_link() {
        let a = qemu_boot_args("abc");
        assert!(
            a.contains("ip=10.0.2.15::10.0.2.2:255.255.255.0::eth0:off"),
            "{a}"
        );
        assert!(
            a.contains("cua.agent=tcp:3212 cua.key=abc cua.dns=10.0.2.3"),
            "{a}"
        );
        assert!(!a.contains("pci=off"), "q35 needs PCI: {a}");
    }

    #[test]
    fn a_qemu_microvm_pauses_over_qmp_and_has_no_memory_snapshots() {
        assert_eq!(Vmm::Qemu.backend(), BackendKind::Firecracker);
        assert_eq!(Vmm::Qemu.accel(), "whpx");
        // Pausing talks to the VM's QMP socket: a VM without one says so.
        let e = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(Ctl::Qemu(PathBuf::from("no-such.sock")).pause())
            .unwrap_err();
        assert!(
            e.to_string().contains("qmp") || e.to_string().contains("QMP"),
            "{e}"
        );
        // Memory cannot be saved under WHPX: restoring is refused by name.
        assert!(
            qemu_unsupported("restoring a snapshot")
                .to_string()
                .contains("QEMU")
        );
    }

    #[test]
    fn boot_args_configure_the_guest_network() {
        let a = boot_args();
        assert!(
            a.contains("ip=172.16.0.2::172.16.0.1:255.255.255.252::eth0:off"),
            "{a}"
        );
        assert!(a.contains("reboot=k"));
    }

    /// A resolver that hands out one prepared layer.
    struct OneLayer {
        layer: PathBuf,
    }

    #[async_trait::async_trait]
    impl RootfsResolver for OneLayer {
        async fn resolve_rootfs(
            &self,
            _reference: &str,
            _arch: Arch,
            _creds: Option<&RegistryCredentials>,
        ) -> Result<crate::runtime::RootfsLayers> {
            Ok(crate::runtime::RootfsLayers {
                digest: "sha256:0123456789abcdef".into(),
                layers: vec![self.layer.clone()],
                config: crate::runtime::OciRunConfig {
                    cmd: vec!["/bin/sh".into()],
                    ..Default::default()
                },
            })
        }
    }

    /// An image without cua-spacesd gets the binary as one more layer of
    /// its rootfs, in a base of its own; the image as it is keeps its base.
    #[tokio::test]
    async fn an_injected_rootfs_holds_the_binary_in_a_base_of_its_own() {
        use backhand::{FilesystemReader, InnerNode};
        let d = tempfile::tempdir().unwrap();
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_size(5);
        h.set_mode(0o644);
        b.append_data(&mut h, "etc/os-release", &b"alpine"[..5])
            .unwrap();
        let layer = d.path().join("l0.tar");
        std::fs::write(&layer, b.into_inner().unwrap()).unwrap();
        let binary = d.path().join("cua-spacesd-linux-x");
        std::fs::write(&binary, b"static-spacesd").unwrap();
        let rt = MicroVmRuntime::new(MicroVmConfig {
            root: d.path().join("root"),
            resolver: Some(Arc::new(OneLayer { layer })),
            // The in-process squashfs writer, as on a Mac.
            vmm: Vmm::Vz,
            base_format: BaseFormat::Squashfs,
            ..Default::default()
        });
        let (plain, _) = rt
            .ensure_rootfs("alpine:3.20", None, BaseFormat::Squashfs, None)
            .await
            .unwrap();
        let (injected, run) = rt
            .ensure_rootfs("alpine:3.20", None, BaseFormat::Squashfs, Some(&binary))
            .await
            .unwrap();
        assert_eq!(plain, "0123456789abcdef");
        assert!(injected.starts_with("0123456789abcdef-sd"), "{injected}");
        assert_eq!(run.cmd, ["/bin/sh"]);
        // Built once: asking again finds it.
        let (again, _) = rt
            .ensure_rootfs("alpine:3.20", None, BaseFormat::Squashfs, Some(&binary))
            .await
            .unwrap();
        assert_eq!(again, injected);

        let fs = FilesystemReader::from_reader(std::io::BufReader::new(
            std::fs::File::open(rt.base_dir(&injected).join(BaseFormat::Squashfs.file())).unwrap(),
        ))
        .unwrap();
        let node = |p: &str| {
            fs.files()
                .find(|n| n.fullpath == Path::new(p))
                .unwrap_or_else(|| panic!("{p} is missing"))
        };
        let InnerNode::File(f) = &node("/.cua/bin/cua-spacesd").inner else {
            panic!("not a file")
        };
        let mut got = Vec::new();
        std::io::Read::read_to_end(&mut fs.file(f).reader(), &mut got).unwrap();
        assert_eq!(got, b"static-spacesd");
        assert_eq!(node("/.cua/bin/cua-spacesd").header.permissions, 0o555);
        assert_eq!(node("/.cua/bin").header.permissions, 0o755);
        assert!(
            fs.files()
                .any(|n| n.fullpath == Path::new("/etc/os-release"))
        );
        // The image as it is has no such file.
        let plain_fs = FilesystemReader::from_reader(std::io::BufReader::new(
            std::fs::File::open(rt.base_dir(&plain).join(BaseFormat::Squashfs.file())).unwrap(),
        ))
        .unwrap();
        assert!(!plain_fs.files().any(|n| n.fullpath.starts_with("/.cua")));
    }

    #[tokio::test]
    async fn state_round_trips_and_missing_names_are_not_found() {
        let d = tempfile::tempdir().unwrap();
        let rt = MicroVmRuntime::new(MicroVmConfig {
            root: d.path().to_path_buf(),
            ..Default::default()
        });
        assert!(matches!(
            rt.status("nope").await,
            Err(VmmError::NotFound(_))
        ));
        let meta = SnapshotMeta {
            name: "c".into(),
            source: None,
            image: "img".into(),
            base: "abc".into(),
            base_format: BaseFormat::Squashfs,
            cpus: 2,
            memory_mb: 1024,
            disk_gb: 4,
            ports: vec![3211],
            boot: BootConfig {
                argv: vec!["/bin/true".into()],
                ..Default::default()
            },
            probes: vec![Probe::tcp(3211)],
            restrict_network: false,
            egress: None,
            network: None,
            memory: false,
            created_at: 0,
            pinned: false,
        };
        let st = rt.new_state("vm1", &meta);
        rt.save(&st).unwrap();
        assert_eq!(rt.status("vm1").await.unwrap(), Status::Stopped);
        let list = rt.list().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].backend, rt.kind());
        let ep = rt.endpoints("vm1").await.unwrap();
        assert!(ep.serial_log.unwrap().ends_with("vm1/console.log"));
        assert!(matches!(
            rt.fork("missing", "vm2").await,
            Err(VmmError::NotFound(_))
        ));
        // A golden key depends on what shapes the guest, not on its name.
        let initrd = PathBuf::from("/x/0123.cpio");
        let mut other = rt.new_state("vm9", &meta);
        assert_eq!(rt.golden_key(&st, &initrd), rt.golden_key(&other, &initrd));
        other.memory_mb = 2048;
        assert_ne!(rt.golden_key(&st, &initrd), rt.golden_key(&other, &initrd));
        // One recorded with the internet is not for a VM without it.
        let mut closed = st.clone();
        closed.network = Some(crate::network::NetworkSettings::none());
        assert_ne!(rt.golden_key(&st, &initrd), rt.golden_key(&closed, &initrd));
        let key = rt.golden_key(&closed, &initrd);
        closed.network.as_mut().unwrap().widened_by = Some("user@2026-01-01T00:00:00Z".into());
        assert_eq!(rt.golden_key(&closed, &initrd), key);
        rt.delete("vm1").await.unwrap();
        assert!(rt.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_pinned_checkpoint_is_kept_until_unpinned() {
        let d = tempfile::tempdir().unwrap();
        let rt = MicroVmRuntime::new(MicroVmConfig {
            root: d.path().to_path_buf(),
            ..Default::default()
        });
        let st = rt.new_state(
            "vm1",
            &SnapshotMeta {
                name: "c".into(),
                source: None,
                image: "img".into(),
                base: "abc".into(),
                base_format: BaseFormat::Squashfs,
                cpus: 1,
                memory_mb: 512,
                disk_gb: 1,
                ports: vec![],
                boot: BootConfig::default(),
                probes: vec![],
                restrict_network: false,
                egress: None,
                network: None,
                memory: false,
                created_at: 0,
                pinned: false,
            },
        );
        rt.save(&st).unwrap();
        std::fs::write(rt.dir("vm1").join("scratch.ext4"), b"disk").unwrap();
        // A stopped VM's checkpoint is its disk.
        rt.checkpoint("vm1", "world").await.unwrap();
        assert!(matches!(
            rt.pin_checkpoint("missing", true),
            Err(VmmError::NotFound(_))
        ));
        rt.pin_checkpoint("world", true).unwrap();
        let e = rt.delete_checkpoint("world").await.unwrap_err();
        assert!(matches!(e, VmmError::Invalid(_)), "{e}");
        assert!(e.to_string().contains("pinned"), "{e}");
        assert!(list_checkpoints(&rt)[0].pinned);
        rt.pin_checkpoint("world", false).unwrap();
        rt.delete_checkpoint("world").await.unwrap();
        assert!(list_checkpoints(&rt).is_empty());
    }

    #[tokio::test]
    async fn only_a_running_pool_member_can_be_claimed() {
        let d = tempfile::tempdir().unwrap();
        let rt = MicroVmRuntime::new(MicroVmConfig {
            root: d.path().to_path_buf(),
            ..Default::default()
        });
        let id = ClaimIdentity {
            token: Some("t".repeat(32)),
            hostname: None,
            create_id: None,
        };
        assert!(matches!(
            rt.claim("missing", "space", &id).await,
            Err(VmmError::NotFound(_))
        ));
        let meta = SnapshotMeta {
            name: "c".into(),
            source: None,
            image: "img".into(),
            base: "abc".into(),
            base_format: BaseFormat::Ext4Dax,
            cpus: 1,
            memory_mb: 512,
            disk_gb: 1,
            ports: vec![],
            boot: BootConfig::default(),
            probes: vec![],
            restrict_network: false,
            egress: None,
            network: None,
            memory: false,
            created_at: 0,
            pinned: false,
        };
        // A Space (not a member), and a stopped member: both refused, and
        // neither is renamed.
        let mut st = rt.new_state("plain", &meta);
        rt.save(&st).unwrap();
        assert!(matches!(
            rt.claim("plain", "space", &id).await,
            Err(VmmError::Invalid(_))
        ));
        st.name = "member".into();
        st.pool_member = true;
        rt.save(&st).unwrap();
        assert!(matches!(
            rt.claim("member", "space", &id).await,
            Err(VmmError::Invalid(_))
        ));
        assert!(rt.load("member").is_ok());
        assert!(matches!(rt.load("space"), Err(VmmError::NotFound(_))));
    }

    /// A standby of a checkpoint is hidden from lists, is not a pool member
    /// (the daemon's pools never see it), and is removed with its checkpoint or
    /// when it never finished booting.
    #[tokio::test]
    async fn standbys_are_hidden_and_reaped_with_their_checkpoint() {
        let d = tempfile::tempdir().unwrap();
        let rt = MicroVmRuntime::new(MicroVmConfig {
            root: d.path().to_path_buf(),
            vmm: Vmm::Qemu,
            ..Default::default()
        });
        let meta = SnapshotMeta {
            name: "ck".into(),
            source: None,
            image: "img".into(),
            base: "abc".into(),
            base_format: BaseFormat::Ext4Dax,
            cpus: 1,
            memory_mb: 512,
            disk_gb: 1,
            ports: vec![],
            boot: BootConfig::default(),
            probes: vec![],
            restrict_network: false,
            egress: None,
            network: None,
            memory: false,
            created_at: 0,
            pinned: false,
        };
        let mut sb = rt.new_state("sb-1", &meta);
        sb.standby_of = Some("ck".into());
        rt.save(&sb).unwrap();
        rt.save(&rt.new_state("plain", &meta)).unwrap();
        let names: Vec<String> = Runtime::list(&rt)
            .await
            .unwrap()
            .into_iter()
            .map(|i| i.name)
            .collect();
        assert_eq!(names, vec!["plain".to_string()]);
        assert!(!rt.load("sb-1").unwrap().pool_member);
        // Its checkpoint is gone: reaped; the plain Space stays.
        rt.reap_standbys().await;
        assert!(matches!(rt.load("sb-1"), Err(VmmError::NotFound(_))));
        assert!(rt.load("plain").is_ok());
    }

    /// A rootfs an older cua built is not used for a new VM, while a VM or
    /// snapshot recorded on one still finds that exact file.
    #[test]
    fn an_older_ext4_rootfs_is_rebuilt_for_new_vms() {
        let d = tempfile::tempdir().unwrap();
        let rt = MicroVmRuntime::new(MicroVmConfig {
            root: d.path().to_path_buf(),
            ..Default::default()
        });
        let dir = rt.base_dir("abc");
        std::fs::create_dir_all(&dir).unwrap();
        let meta = BaseMeta {
            reference: "img".into(),
            run: run(),
            pinned: vec![],
            spacesd: None,
        };
        std::fs::write(dir.join("image.json"), serde_json::to_vec(&meta).unwrap()).unwrap();
        std::fs::write(dir.join(".complete-ext4"), "sha256:abc").unwrap();
        assert!(rt.built_base("img", BaseFormat::Ext4Dax, None).is_none());
        let image = dir.join(BaseFormat::Ext4Dax.file());
        rootfs::expand_template(rootfs::SCRATCH_TEMPLATE, &image, 1).unwrap();
        std::fs::write(dir.join(BaseFormat::Ext4Dax.marker()), "sha256:abc").unwrap();
        assert!(rt.built_base("img", BaseFormat::Ext4Dax, None).is_some());

        let recorded: BaseFormat = serde_json::from_str("\"ext4_dax\"").unwrap();
        assert_eq!(recorded.file(), "rootfs.ext4");
        assert_ne!(BaseFormat::Ext4Dax.file(), recorded.file());
        assert_eq!(
            serde_json::to_string(&BaseFormat::Ext4Dax).unwrap(),
            "\"ext4_dax_v2\""
        );
    }

    fn meta(name: &str) -> SnapshotMeta {
        SnapshotMeta {
            name: name.into(),
            source: None,
            image: "img".into(),
            base: "abc".into(),
            base_format: BaseFormat::Squashfs,
            cpus: 1,
            memory_mb: 512,
            disk_gb: 1,
            ports: vec![],
            boot: BootConfig::default(),
            probes: vec![],
            restrict_network: false,
            egress: None,
            network: None,
            memory: false,
            created_at: 0,
            pinned: false,
        }
    }

    /// A runtime over `root` with stopped VMs `names`, whose disk holds the
    /// VM's name.
    fn with_vms(root: &Path, names: &[&str]) -> MicroVmRuntime {
        let rt = MicroVmRuntime::new(MicroVmConfig {
            root: root.to_path_buf(),
            ..Default::default()
        });
        for n in names {
            rt.save(&rt.new_state(n, &meta("c"))).unwrap();
            std::fs::write(rt.dir(n).join("scratch.ext4"), n).unwrap();
        }
        rt
    }

    /// A name that leads out of the root is no VM's and no checkpoint's,
    /// whatever is there.
    #[tokio::test]
    async fn a_name_that_is_a_path_reaches_nothing() {
        let d = tempfile::tempdir().unwrap();
        let rt = with_vms(&d.path().join("root"), &["vm", "../../out"]);
        let out = rt.dir("../../out");
        for r in [
            rt.load("../../out").map(drop),
            rt.stop("../../out").await,
            rt.fork("../../out", "new").await,
            rt.delete("../../out").await,
        ] {
            assert!(matches!(r, Err(VmmError::NotFound(_))), "{r:?}");
        }
        assert!(out.join("scratch.ext4").exists() && out.join("state.json").exists());
        assert!(!rt.dir("new").exists());
    }

    /// A fork that fails removes what it made, never a directory that was
    /// there before it.
    #[tokio::test]
    async fn a_failed_fork_leaves_what_it_did_not_make() {
        let d = tempfile::tempdir().unwrap();
        let rt = with_vms(d.path(), &["vm"]);
        std::fs::create_dir_all(rt.dir("new")).unwrap();
        std::fs::write(rt.dir("new").join("mine"), b"").unwrap();
        assert!(rt.fork("missing", "new").await.is_err());
        assert!(rt.dir("new").join("mine").exists());
        let e = rt.fork("vm", "new").await.unwrap_err();
        assert!(matches!(e, VmmError::AlreadyExists(_)), "{e}");
        assert!(rt.dir("new").join("mine").exists());

        std::fs::remove_file(rt.dir("vm").join("scratch.ext4")).unwrap();
        assert!(rt.fork("vm", "other").await.is_err());
        assert!(!rt.dir("other").exists());
    }

    /// A snapshot pauses the VM while it is written. When its caller goes
    /// away meanwhile, or it fails, the VM runs again.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_snapshot_cut_short_resumes_the_vm() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
        for save_fails in [false, true] {
            let d = tempfile::tempdir().unwrap();
            let mut rt = with_vms(d.path(), &["vm"]);
            rt.cfg.vmm = Vmm::Vz;
            let mut st = rt.load("vm").unwrap();
            st.set_process(ProcId::of(std::process::id()));
            st.sock_id = Some("s".into());
            rt.save(&st).unwrap();
            std::fs::create_dir_all(rt.run_dir("s")).unwrap();
            let monitor = tokio::net::UnixListener::bind(rt.run_dir("s").join("api.sock")).unwrap();
            let ops = Arc::new(std::sync::Mutex::new(Vec::new()));
            let log = ops.clone();
            tokio::spawn(async move {
                let mut held = Vec::new();
                while let Ok((c, _)) = monitor.accept().await {
                    let mut c = BufReader::new(c);
                    let mut line = String::new();
                    c.read_line(&mut line).await.unwrap();
                    let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let op = v["op"].as_str().unwrap().to_string();
                    let reply = match op.as_str() {
                        "save" if save_fails => Some("{\"ok\":false,\"error\":\"full\"}\n"),
                        // It never ends.
                        "save" => None,
                        _ => Some("{\"ok\":true,\"state\":\"running\"}\n"),
                    };
                    log.lock().unwrap().push(op);
                    match reply {
                        Some(r) => c.write_all(r.as_bytes()).await.unwrap(),
                        None => held.push(c),
                    }
                }
            });
            let sent = |op: &str| ops.lock().unwrap().iter().any(|o| o == op);
            let until = async |op: &str| {
                while !sent(op) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            {
                let checkpoint = rt.checkpoint("vm", "ck");
                tokio::pin!(checkpoint);
                tokio::select! {
                    r = &mut checkpoint => assert!(save_fails && r.is_err(), "{r:?}"),
                    () = until("save"), if !save_fails => {}
                    () = tokio::time::sleep(Duration::from_secs(20)) => panic!("{ops:?}"),
                }
            }
            let resumed = tokio::time::timeout(Duration::from_secs(5), until("resume")).await;
            assert!(resumed.is_ok(), "{ops:?}");
            assert!(!rt.checkpoint_dir("ck").join("meta.json").exists());
        }
    }

    /// A start dropped while its monitor comes up leaves a VM that is known,
    /// so that a delete ends it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_start_cut_short_leaves_a_monitor_that_a_delete_ends() {
        use std::os::unix::fs::PermissionsExt as _;
        crate::host::temp_home();
        let bin = host::cua_home().join("bin").join("cua-vz");
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        // It never answers.
        std::fs::write(&bin, "#!/bin/sh\nexec sleep 20\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let d = tempfile::tempdir().unwrap();
        let mut rt = with_vms(d.path(), &["vm"]);
        rt.cfg.vmm = Vmm::Vz;
        let mut st = rt.load("vm").unwrap();
        st.restrict_network = true;
        let base = rt.base_dir(&st.base);
        std::fs::create_dir_all(&base).unwrap();
        let image = base.join(st.base_format.file());
        // A squashfs superblock that says it is all there is.
        let mut squashfs = [0u8; 48];
        squashfs[..4].copy_from_slice(b"hsqs");
        squashfs[40] = 48;
        std::fs::write(&image, squashfs).unwrap();
        Marker::write(&base.join(st.base_format.marker()), "c", &image).unwrap();
        rt.save(&st).unwrap();
        let (kernel, initrd) = (d.path().join("k"), d.path().join("i"));
        let start = rt.launch_vz(&mut st, &kernel, &initrd, None, Duration::from_secs(60));
        let cut = tokio::time::timeout(Duration::from_secs(2), start).await;
        assert!(cut.is_err(), "{cut:?}");
        let id = rt.load("vm").unwrap().fc_process_id.expect("recorded");
        assert!(is_up(Some(&id)));
        rt.delete("vm").await.unwrap();
        assert!(!is_up(Some(&id)));
    }

    /// An image cut off by a power loss is built again, whether its marker
    /// recorded a size or is an older cua's, and no VM starts on it.
    #[tokio::test]
    async fn a_cut_off_rootfs_is_never_trusted() {
        let d = tempfile::tempdir().unwrap();
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_size(6);
        h.set_mode(0o644);
        b.append_data(&mut h, "etc/os-release", &b"alpine"[..])
            .unwrap();
        let layer = d.path().join("l0.tar");
        std::fs::write(&layer, b.into_inner().unwrap()).unwrap();
        let rt = MicroVmRuntime::new(MicroVmConfig {
            root: d.path().join("root"),
            resolver: Some(Arc::new(OneLayer { layer })),
            vmm: Vmm::Vz,
            ..Default::default()
        });
        for format in [BaseFormat::Squashfs, BaseFormat::Ext4Dax] {
            let build = || rt.ensure_rootfs("alpine:3.20", None, format, None);
            let (base, _) = build().await.unwrap();
            let dir = rt.base_dir(&base);
            let (image, marker) = (dir.join(format.file()), dir.join(format.marker()));
            let whole = std::fs::read(&image).unwrap();
            let taken = publish::fs_bytes(&image).unwrap() as usize;
            let mut st = rt.new_state("vm", &meta("c"));
            (st.base, st.base_format) = (base, format);
            assert_eq!(rt.base_image(&st).unwrap(), image);
            let recorded = Marker::read(&marker).unwrap();
            assert_eq!(recorded.id, "sha256:0123456789abcdef");
            assert_eq!(recorded.size, Some(whole.len() as u64));

            for (marked, left) in [
                (true, whole.len() - 1),
                (true, 0),
                // Past what the filesystem takes there is only padding.
                (false, taken - 1),
                (false, 0),
            ] {
                if !marked {
                    std::fs::write(&marker, "sha256:0123456789abcdef").unwrap();
                    assert!(
                        rt.built_base("alpine:3.20", format, None).is_some(),
                        "an older cua's whole image is kept"
                    );
                }
                std::fs::write(&image, &whole[..left]).unwrap();
                assert!(rt.built_base("alpine:3.20", format, None).is_none());
                let e = rt.base_image(&st).unwrap_err().to_string();
                assert!(e.contains("cut off"), "{e}");
                build().await.unwrap();
                assert_eq!(std::fs::read(&image).unwrap().len(), whole.len());
                assert!(rt.built_base("alpine:3.20", format, None).is_some());
                assert!(rt.base_image(&st).is_ok());
            }
        }
    }

    /// Many VMs, through two runtimes (two processes share the files the same
    /// way), save one checkpoint name at once: one of them does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn one_of_many_checkpoints_of_a_name_is_saved() {
        let d = tempfile::tempdir().unwrap();
        let names = ["v0", "v1", "v2", "v3", "v4", "v5", "v6", "v7"];
        let rts = [(); 2].map(|()| Arc::new(with_vms(d.path(), &names)));
        for round in 0..10 {
            let name = format!("world-{round}");
            let mut all = tokio::task::JoinSet::new();
            for (i, vm) in names.into_iter().enumerate() {
                let (rt, name) = (rts[i % 2].clone(), name.clone());
                all.spawn(async move { (vm, rt.checkpoint(vm, &name).await) });
            }
            let (saved, refused): (Vec<_>, Vec<_>) = all
                .join_all()
                .await
                .into_iter()
                .partition(|(_, r)| r.is_ok());
            assert_eq!(saved.len(), 1, "{saved:?}");
            for (_, r) in refused {
                assert!(matches!(r, Err(VmmError::AlreadyExists(_))), "{r:?}");
            }
            // And it is the one that was told so.
            let ckpt = rts[0].checkpoint_dir(&name);
            let disk = std::fs::read_to_string(ckpt.join("scratch.ext4")).unwrap();
            assert_eq!(disk, saved[0].0);
            let source = rts[0].read_meta(&ckpt).unwrap().source;
            assert_eq!(source.as_deref(), Some(saved[0].0));
        }
        assert_eq!(list_checkpoints(&rts[0]).len(), 10);
    }

    #[tokio::test]
    async fn checkpoints_that_differ_after_a_dot_do_not_mix() {
        let d = tempfile::tempdir().unwrap();
        let rt = with_vms(d.path(), &["one", "two"]);
        let (b, c) = tokio::join!(rt.checkpoint("one", "a.b"), rt.checkpoint("two", "a.c"));
        b.unwrap();
        c.unwrap();
        for (ckpt, vm) in [("a.b", "one"), ("a.c", "two")] {
            let dir = rt.checkpoint_dir(ckpt);
            assert_eq!(
                std::fs::read_to_string(dir.join("scratch.ext4")).unwrap(),
                vm
            );
            assert_eq!(rt.read_meta(&dir).unwrap().source.as_deref(), Some(vm));
        }
        // Nothing half written is left, or listed.
        let mut left: Vec<_> = std::fs::read_dir(d.path().join("checkpoints"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(left, [".locks", "a.b", "a.c"]);
        assert_eq!(list_checkpoints(&rt).len(), 2);
    }

    #[tokio::test]
    async fn a_reserved_checkpoint_name_is_neither_saved_nor_deleted() {
        let d = tempfile::tempdir().unwrap();
        let rt = with_vms(d.path(), &["vm"]);
        rt.checkpoint("vm", "kept").await.unwrap();
        let held = rt.reserve_checkpoint("kept").unwrap().unwrap();
        assert!(rt.delete_checkpoint("kept").await.is_err());
        drop(held);
        rt.delete_checkpoint("kept").await.unwrap();
        // A failed save frees the name, and so does a deletion cut short.
        assert!(rt.checkpoint("missing", "kept").await.is_err());
        std::fs::create_dir_all(rt.checkpoint_dir("kept")).unwrap();
        std::fs::write(rt.checkpoint_dir("kept").join("mem"), b"old").unwrap();
        rt.checkpoint("vm", "kept").await.unwrap();
        assert!(!rt.checkpoint_dir("kept").join("mem").exists());
    }

    /// Once a restored guest runs, no state on disk names its snapshot: a
    /// start interrupted right there cannot load old memory over a disk the
    /// guest has changed.
    #[tokio::test]
    async fn a_snapshot_is_recorded_as_used_before_its_guest_runs() {
        let d = tempfile::tempdir().unwrap();
        let rt = with_vms(d.path(), &["fork"]);
        let mut st = rt.load("fork").unwrap();
        st.restore_from = Some(d.path().join("snap"));
        rt.save(&st).unwrap();
        let mut resumed = false;
        rt.run_restored(&mut st, async || {
            assert_eq!(rt.load("fork").unwrap().restore_from, None);
            resumed = true;
            Ok(())
        })
        .await
        .unwrap();
        assert!(resumed);
        // Whether it ran or not is unknown when resuming fails: still used.
        st.restore_from = Some(d.path().join("snap"));
        rt.save(&st).unwrap();
        let e = rt
            .run_restored(&mut st, async || Err(VmmError::other("gone")))
            .await;
        assert!(e.is_err() && st.restore_from.is_none());
        assert_eq!(rt.load("fork").unwrap().restore_from, None);
    }

    /// A VM's pid went to another program: neither a stop nor a delete ends
    /// it. An older cua's bare pid is that program too, unless it runs in the
    /// VM's directory; then it may be the monitor, and the VM keeps its files.
    #[cfg(unix)]
    #[tokio::test]
    async fn only_a_known_monitor_is_ever_stopped() {
        let d = tempfile::tempdir().unwrap();
        let rt = with_vms(d.path(), &["reused", "bare", "unsure"]);
        let sleeper = |dir: &Path| {
            std::process::Command::new("sleep")
                .arg("60")
                .current_dir(dir)
                .spawn()
                .unwrap()
        };
        let mut other = sleeper(d.path());
        let mut inside = sleeper(&rt.dir("unsure"));
        let edit = |name: &str, change: &dyn Fn(&mut VmState)| {
            let mut st = rt.load(name).unwrap();
            change(&mut st);
            rt.save(&st).unwrap();
        };
        let id = ProcId::of(other.id()).unwrap();
        edit("reused", &|st| {
            st.set_process(Some(ProcId {
                start: id.start - 1,
                ..id.clone()
            }))
        });
        edit("bare", &|st| st.fc_pid = Some(id.pid));
        edit("unsure", &|st| st.fc_pid = Some(inside.id()));
        for name in ["reused", "bare", "unsure"] {
            assert_eq!(rt.status(name).await.unwrap(), Status::Stopped, "{name}");
        }
        for name in ["reused", "bare"] {
            rt.stop(name).await.unwrap();
            assert_eq!(rt.load(name).unwrap().fc_pid, None);
            rt.delete(name).await.unwrap();
            assert!(!rt.dir(name).exists());
        }
        for e in [rt.stop("unsure").await, rt.delete("unsure").await] {
            let e = e.unwrap_err().to_string();
            assert!(e.contains("left alone"), "{e}");
        }
        assert_eq!(rt.load("unsure").unwrap().fc_pid, Some(inside.id()));
        assert!(rt.dir("unsure").join("scratch.ext4").exists());
        for child in [&mut other, &mut inside] {
            assert!(child.try_wait().unwrap().is_none());
            child.kill().unwrap();
            child.wait().unwrap();
        }
    }

    /// A claimed member keeps the tree address it runs with.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_claim_keeps_the_members_tree_address() {
        crate::host::temp_home();
        crate::tree::force_enabled_in_this_test();
        let d = tempfile::tempdir().unwrap();
        let rt = with_vms(d.path(), &["tree-vm-member"]);
        let mut monitor = std::process::Command::new("sleep")
            .arg("60")
            .current_dir(rt.dir("tree-vm-member"))
            .spawn()
            .unwrap();
        let mut st = rt.load("tree-vm-member").unwrap();
        st.pool_member = true;
        st.set_process(ProcId::of(monitor.id()));
        rt.save(&st).unwrap();
        let had = crate::tree::join(
            &tree_key("tree-vm-member"),
            None,
            &rt.dir("tree-vm-member"),
            true,
        )
        .unwrap();
        // There is no guest to take the new identity, so the claim ends the
        // "monitor"; the VM has its new name by then.
        rt.claim("tree-vm-member", "tree-vm", &ClaimIdentity::default())
            .await
            .unwrap_err();
        monitor.wait().unwrap();
        let next = crate::tree::assign(&tree_key("tree-vm-next"), None).unwrap();
        assert_ne!(next, had.addr);
        assert_eq!(crate::tree::address_by_name("tree-vm"), Some(had.addr));
    }

    /// A fork of a memory checkpoint has nothing of its own until it starts:
    /// the checkpoint stays until then.
    #[tokio::test]
    async fn a_memory_checkpoint_outlives_its_forks_that_have_not_started() {
        let d = tempfile::tempdir().unwrap();
        let rt = with_vms(d.path(), &[]);
        let ckpt = rt.checkpoint_dir("ck");
        std::fs::create_dir_all(&ckpt).unwrap();
        let saved = SnapshotMeta {
            memory: true,
            ..meta("ck")
        };
        std::fs::write(ckpt.join("meta.json"), serde_json::to_vec(&saved).unwrap()).unwrap();
        std::fs::write(ckpt.join("scratch.ext4"), b"disk").unwrap();
        rt.fork("ck", "fork").await.unwrap();
        let e = rt.delete_checkpoint("ck").await.unwrap_err().to_string();
        assert!(e.contains("fork 'fork'"), "{e}");
        assert_eq!(std::fs::read(ckpt.join("scratch.ext4")).unwrap(), b"disk");
        rt.delete("fork").await.unwrap();
        rt.delete_checkpoint("ck").await.unwrap();
        assert!(!ckpt.exists());
    }

    /// A delete never takes a checkpoint a fork is being made from.
    #[tokio::test]
    async fn a_checkpoint_being_forked_is_not_deleted() {
        let d = tempfile::tempdir().unwrap();
        let rt = with_vms(d.path(), &[]);
        std::fs::create_dir_all(rt.checkpoint_dir("ck")).unwrap();
        let held = rt.hold_checkpoint("ck").await.unwrap();
        // Another fork of it is not in the way.
        let other = rt.hold_checkpoint("ck").await.unwrap();
        rt.delete_checkpoint("ck").await.unwrap_err();
        drop(held);
        rt.delete_checkpoint("ck").await.unwrap_err();
        drop(other);
        rt.delete_checkpoint("ck").await.unwrap();
    }

    /// The monitor an older cua started is told by its program and directory;
    /// one this cua starts by its identity.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_known_monitor_is_stopped() {
        use std::io::BufRead as _;
        let d = tempfile::tempdir().unwrap();
        let rt = with_vms(d.path(), &["old", "new"]);
        let program = d.path().join("firecracker");
        std::fs::write(&program, "#!/bin/sh\necho ready\nread go\n").unwrap();
        for name in ["old", "new"] {
            let mut child = std::process::Command::new("/bin/sh")
                .arg(&program)
                .current_dir(rt.dir(name))
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let mut said = String::new();
            std::io::BufReader::new(child.stdout.take().unwrap())
                .read_line(&mut said)
                .unwrap();
            let mut st = rt.load(name).unwrap();
            st.set_process(ProcId::of(child.id()));
            if name == "old" {
                st.fc_process_id = None;
            }
            assert!(rt.running(&st), "{name}");
            rt.kill(&mut st).await.unwrap();
            assert!(!child.wait().unwrap().success(), "{name}");
            assert_eq!((st.fc_pid, st.fc_process_id), (None, None));
        }
    }

    /// Firecracker loads a snapshot paused, so nothing runs before that.
    #[cfg(unix)]
    #[tokio::test]
    async fn firecracker_does_not_resume_what_it_loads() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("api.sock");
        let l = tokio::net::UnixListener::bind(&sock).unwrap();
        let served = tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut got = Vec::new();
            while !got.ends_with(b"}") {
                let mut buf = [0; 1024];
                let n = s.read(&mut buf).await.unwrap();
                got.extend(&buf[..n]);
            }
            s.write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
                .await
                .unwrap();
            String::from_utf8(got).unwrap()
        });
        FcApi::new(&sock)
            .load(Path::new("/s/vmstate"), Path::new("/s/mem"))
            .await
            .unwrap();
        let req = served.await.unwrap();
        assert!(req.contains("/snapshot/load HTTP/1.1"), "{req}");
        assert!(req.contains("\"resume_vm\":false"), "{req}");
    }

    #[test]
    fn a_pool_member_boots_awaiting_its_token() {
        let mut spec = StartSpec::new("m", ImageSource::oci("x"));
        spec.pool_member = true;
        let (boot, token) = MicroVmRuntime::workload(&spec, &run()).unwrap();
        assert!(token.is_none());
        // The same boot as a Space with a token: they share golden
        // snapshots, and the claim's token file is what cua-spacesd follows.
        let with_token = StartSpec::new("s", ImageSource::oci("x")).env("CUA_ENV_TOKEN", "tok");
        assert_eq!(
            MicroVmRuntime::workload(&with_token, &run()).unwrap().0,
            boot
        );
    }
}
