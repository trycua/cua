//! QEMU backend: `qemu-system-*` launched directly on the host.
//!
//! Port of `QEMUBaremetalRuntime` (`cua_sandbox/runtime/qemu.py`) with:
//! * `virt`/`q35` machine selection per guest arch, `hvf`/`kvm`/`whpx`/`tcg`
//!   accelerator detection,
//! * edk2/OVMF discovery (Homebrew ships it under `share/qemu`),
//! * qcow2 chains (image → frozen layers → instance overlay) via `qemu-img`,
//! * user-mode networking with loopback `hostfwd` for declared ports,
//! * a QMP client for screenshots/input/power/pause/snapshots,
//! * free VNC display allocation, serial console log, detached launch + pidfile,
//! * per-instance state under `~/.cua/vmm/qemu/<name>/`.
//!
//! Instances survive the process that started them: all state lives on disk
//! and is reconciled against the pid on every call.

pub mod args;
pub mod disk_arch;
pub mod export;
pub mod firmware;
mod golden;
pub mod img;
mod layers;
pub mod qmp;
pub mod snapshot;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::auto::QemuPackageManager;
use crate::disk_image::{self, AdmittedDisk};
use crate::error::{Result, VmmError};
use crate::exec::{GuestExec, SshExec};
use crate::host;
use crate::process::{self, Found, Liveness, ProcId, Signal};
use crate::registry_auth::registry_of;
use crate::runtime::{CheckpointExport, DiskResolver, GuestIdentity, Runtime};
use crate::types::*;

pub use args::{Firmware, Memory};
pub use qmp::QmpClient;
pub use snapshot::MemorySnapshot;

/// Configuration for [`QemuRuntime`].
#[derive(Clone)]
pub struct QemuConfig {
    /// State root (default `~/.cua/vmm/qemu`).
    pub root: PathBuf,
    /// Resolves [`ImageSource::Oci`] references (containerDisks) to local disks.
    pub resolver: Option<Arc<dyn DiskResolver>>,
    /// Allow installing QEMU through the host package manager when missing.
    pub allow_install: bool,
    /// How long `stop` waits for an ACPI shutdown before forcing `quit`.
    pub graceful_stop: Duration,
    /// Allocate a VNC display per instance.
    pub vnc: bool,
    /// Override the accelerator (`hvf`/`kvm`/`whpx`/`tcg`); auto when `None`.
    pub accel: Option<String>,
    /// Gives a VM restored from shared memory its own identity (its
    /// cua-spacesd token, clock, entropy, machine-id). Without it no VM is
    /// restored from memory: every start boots cold and running VMs fork
    /// by disk only.
    pub identity: Option<Arc<dyn GuestIdentity>>,
    /// Warm starts: the first start of a configuration records a golden
    /// memory snapshot of a booted guest, before it has an identity, and
    /// later starts restore it ([`snapshot`]). `CUA_QEMU_WARM=0` turns it
    /// off.
    pub warm: bool,
    /// Admission limits for the VMs this runtime starts
    /// ([`crate::density`]; `CUA_VM_*`).
    pub density: crate::density::DensityConfig,
    /// Free page reporting (a virtio-balloon) for VMs with anonymous RAM:
    /// on by default where QEMU's discard returns memory to the host
    /// (Linux); `CUA_QEMU_FREE_PAGE_REPORTING=1` turns it on elsewhere,
    /// `0` off.
    pub free_page_reporting: bool,
    /// Golden snapshots kept beyond those in use: least recently used
    /// removed first. One a VM or a checkpoint (pinned or not) is layered
    /// on is never removed and does not count. `CUA_QEMU_GOLDEN_KEEP`
    /// overrides the default of 3.
    pub golden_keep: usize,
    /// Refuse a new instance before its image is pulled when
    /// `qemu-system-<arch>` or `qemu-img` is missing (a VM image can be
    /// gigabytes, and neither tool is optional).
    pub preflight_tools: bool,
}

impl Default for QemuConfig {
    fn default() -> Self {
        Self {
            root: host::cua_home().join("vmm").join("qemu"),
            resolver: None,
            allow_install: false,
            graceful_stop: Duration::from_secs(30),
            vnc: true,
            accel: None,
            identity: None,
            warm: std::env::var("CUA_QEMU_WARM").map_or(true, |v| v != "0"),
            density: crate::density::DensityConfig::from_env(),
            free_page_reporting: free_page_reporting_default(
                std::env::consts::OS,
                std::env::var("CUA_QEMU_FREE_PAGE_REPORTING")
                    .ok()
                    .as_deref(),
            ),
            golden_keep: std::env::var("CUA_QEMU_GOLDEN_KEEP")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(3),
            preflight_tools: true,
        }
    }
}

/// The free-block size, as a page order, a guest with the balloon reports
/// from (3: 32 KiB). Linux reports only free blocks of `pageblock_order` (2
/// MiB) by default, and memory a workload frees is mostly in smaller
/// blocks: measured on KVM, a guest that freed 288 MiB of tmpfs had one
/// new 2 MiB block and returned nothing. Smaller reports split the host's
/// transparent huge pages for that memory; dense VMs that mostly wait
/// prefer the memory back.
pub const PAGE_REPORTING_ORDER: u32 = 3;

/// The cloud-config part that sets [`PAGE_REPORTING_ORDER`] at every boot.
const PAGE_REPORTING_PART: &str = "#cloud-config\nbootcmd:\n  - [sh, -c, 'echo 3 > /sys/module/page_reporting/parameters/page_reporting_order 2>/dev/null || true']\n";

/// Whether VMs with anonymous RAM get free page reporting on `os`.
///
/// QEMU returns a reported page with `madvise(MADV_DONTNEED)`. On Linux
/// that frees it at once. On macOS it is only a hint that leaves the page
/// resident and charged to QEMU (measured: a 512 MiB anonymous region keeps
/// its 512 MiB footprint after `MADV_DONTNEED`; only `MADV_FREE_REUSABLE`
/// or a fresh mapping return it), so there the guest would report for
/// nothing; it is off unless asked for (a QEMU that discards differently).
/// Whether a memory checkpoint's stream should be turned into a shared
/// `mem.ram` for copy-on-write forks: only a stream that holds the RAM, and
/// never one of a VM with free page reporting (its restores keep the
/// balloon, which must not discard pages of a RAM file other VMs map).
pub(crate) fn needs_shared_ram(snap: &MemorySnapshot) -> bool {
    snap.ram_file.is_none() && !snap.free_page_reporting
}

pub fn free_page_reporting_default(os: &str, env: Option<&str>) -> bool {
    match env.map(str::trim) {
        Some("1" | "on" | "true" | "yes") => true,
        Some("0" | "off" | "false" | "no") => false,
        _ => os == "linux",
    }
}

/// What a state entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    /// A bootable sandbox.
    Instance,
    /// An immutable fork source created by `ensure_base`.
    Base,
    /// An immutable fork source created by `checkpoint` of a stopped instance.
    Checkpoint,
}

const BOOT_CONFIG: &str = "boot-config.json";
const KEEP_SEED_LABEL: &str = "cua.vmm.keep-seed";
/// A resize boots the VM again on the host ports it had (its forwards, QMP
/// and VNC), so whatever holds its endpoints (a daemon's cached connection,
/// an SDK handle, a viewer) reaches the new run where it reached the old.
/// A port taken meanwhile falls back to fresh ones ([`Self::launch_admitted`]).
const KEEP_PORTS_LABEL: &str = "cua.vmm.keep-ports";

#[derive(Default, Serialize, Deserialize)]
struct BootConfig {
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    command: Option<Vec<String>>,
    #[serde(default)]
    cloud_init_user_data: Option<String>,
}

/// Persisted per-instance state (`<root>/<name>/state.json`).
#[derive(Clone, Serialize, Deserialize)]
pub struct QemuState {
    pub name: String,
    pub kind: EntryKind,
    pub arch: Arch,
    pub os: GuestOs,
    /// Top of the disk chain (the only file QEMU writes, for instances).
    pub disk: PathBuf,
    pub disk_format: String,
    #[serde(default)]
    pub install_iso: Option<PathBuf>,
    #[serde(default)]
    pub seed_iso: Option<PathBuf>,
    pub firmware: Firmware,
    pub cpus: u32,
    pub memory_mb: u64,
    /// Guest → host forwards of the current/last run.
    #[serde(default)]
    pub ports: BTreeMap<u16, u16>,
    #[serde(default)]
    pub vnc_display: Option<u16>,
    #[serde(default)]
    pub qmp_port: Option<u16>,
    /// Where QMP listens when not on `qmp_port`: `unix:<path>` (a unix
    /// socket in a private directory) or `pipe:<name>` (a Windows named
    /// pipe). Never a TCP port: the guest's user-mode network maps its
    /// host alias (`10.0.2.2`) to the host's loopback. `None`: `qmp_port`
    /// (a VM started by an older cua).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qmp_socket: Option<String>,
    /// The VNC password of the current run: the display listens on the
    /// host's loopback, which the guest can reach, so it never opens
    /// without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vnc_password: Option<String>,
    /// Its process, while [`Self::process_id`] says so ([`Self::process`]).
    #[serde(default)]
    pub pid: Option<u32>,
    /// Which process [`Self::pid`] was when it was recorded; `None`: by an
    /// older cua, which kept the number alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_id: Option<ProcId>,
    #[serde(default)]
    pub accel: String,
    #[serde(default)]
    pub ssh: Option<SshAccess>,
    #[serde(default)]
    pub restrict_network: bool,
    /// The egress policy ([`crate::egress`]; `None`: never set). Forks
    /// inherit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress: Option<crate::egress::EgressPolicy>,
    /// Its network settings ([`crate::network`]); `None`: kept from before
    /// them (its egress policy is migrated at start). Forks inherit them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<crate::network::NetworkSettings>,
    /// The current run is inside its own network namespace (pasta), where
    /// the egress policy is enforced.
    #[serde(default)]
    pub netns: bool,
    /// pasta, holding that namespace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pasta_pid: Option<u32>,
    /// The current run's network goes through the Cua network gateway
    /// (macOS and Windows hosts): its readiness-probe endpoint
    /// ([`crate::netgw::probe`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_control: Option<String>,
    #[serde(default)]
    pub extra_args: Vec<String>,
    /// Internal (`savevm`) snapshots taken while running.
    #[serde(default)]
    pub snapshots: Vec<String>,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub source: Option<String>,
    pub created_at: u64,
    /// The GPU option it was created with ([`crate::gpu::VIRGL`]), kept for
    /// every later boot.
    #[serde(default)]
    pub gpu: Option<String>,
    /// A memory snapshot the next start restores instead of booting (a fork
    /// of a running VM or of a memory checkpoint, or a golden snapshot).
    #[serde(default)]
    pub restore_from: Option<MemorySnapshot>,
    /// The memory snapshot a checkpoint entry holds.
    #[serde(default)]
    pub memory: Option<MemorySnapshot>,
    /// How the last start came up: `cold`, `warm` (a golden snapshot) or
    /// `restore` (a fork's or checkpoint's memory).
    #[serde(default)]
    pub last_start: Option<String>,
    /// The current (or last) run has a free-page-reporting balloon. A
    /// memory snapshot of it records this, and VMs restoring the snapshot
    /// get the same device (a migration stream loads only into the device
    /// set it was written from).
    #[serde(default)]
    pub free_page_reporting: bool,
    /// The file the current (or last) run maps as guest RAM: a snapshot's
    /// RAM shared copy-on-write with the other VMs restored from it.
    #[serde(default)]
    pub ram_file: Option<PathBuf>,
    /// The current (or last) run has no display or input hardware (its
    /// guest serves no desktop, `CUA_ENV_NO_DESKTOP`). Recorded in its
    /// memory snapshots like [`Self::free_page_reporting`].
    #[serde(default)]
    pub headless: bool,
    /// A fork source ([`StartSpec::forkable`]): guest RAM is `mem.ram` in
    /// the entry's directory, mapped shared, so a memory checkpoint clones
    /// it instead of writing RAM out.
    #[serde(default)]
    pub shared_memory: bool,
    /// A pinned checkpoint: kept by [`QemuRuntime::prune_checkpoints`] and
    /// refused by `delete_checkpoint` until unpinned.
    #[serde(default)]
    pub pinned: bool,
    /// The VM has the bulk-lane disk ([`crate::bulk`]). Decided when it boots
    /// cold; a memory restore keeps the device set of the snapshot it loads.
    #[serde(default)]
    pub bulk: bool,
    /// swtpm TPM 2.0 with state in `tpm/` of the entry directory; set at
    /// creation for Windows on ARM; forks and checkpoints keep it.
    #[serde(default)]
    pub tpm: bool,
    /// Create attempt id ([`LABEL_CREATE`]) that created or claimed this VM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_id: Option<String>,
}

/// The switch that accepts software emulation of a Windows guest.
pub const ALLOW_EMULATION_ENV: &str = "CUA_ALLOW_SOFTWARE_EMULATION";

/// Whether the person accepted software emulation of Windows
/// ([`ALLOW_EMULATION_ENV`] set to 1, true, yes or on).
pub fn software_emulation_allowed() -> bool {
    std::env::var(ALLOW_EMULATION_ENV)
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

/// What a Windows guest that could only run in software emulation (TCG) is
/// told: why it is not done, and the two ways out. Software emulation takes
/// hours to install Windows and is too slow to use (an agent's screenshot and
/// click loop times out), so cua asks first.
pub fn windows_emulation_message(guest: Arch, host: Arch) -> String {
    let (own, other) = match (guest, host) {
        // Never asked with matching architectures; the plain words anyway.
        (a, b) if a == b => (
            "matching",
            "This computer runs this Windows guest, but only in software emulation here",
        ),
        (Arch::X86_64, Arch::Aarch64) => (
            "ARM64",
            "This Mac runs ARM64 Windows at full speed (and Windows 11 on ARM runs x64 apps), but this image is x64 Windows, which would run in software emulation",
        ),
        _ => (
            "x64",
            "This computer runs x64 Windows at full speed, but this image is ARM64 Windows, which would run in software emulation",
        ),
    };
    let way = if own == "ARM64" {
        "Use Windows 11 (windows:11), which is ARM64"
    } else if own == "matching" {
        "Use a computer with hardware virtualisation (KVM, HVF or WHPX)"
    } else {
        "Use an x64 Windows image (windows:11, windows:2025)"
    };
    format!(
        "{other}: about ten times slower, hours to install, and too slow for an agent to use. {way}, or set {ALLOW_EMULATION_ENV}=1 to accept the slowness"
    )
}

/// A Windows guest never runs under software emulation unless the person
/// asked for it (`QemuConfig::accel`, or [`ALLOW_EMULATION_ENV`]): Windows
/// under TCG takes hours to install and is too slow to use, so the create
/// fails with the way out.
pub(crate) fn refuse_windows_software_emulation(
    os: GuestOs,
    accel: &str,
    asked_for: bool,
    guest: Arch,
) -> Result<()> {
    if os == GuestOs::Windows && accel == "tcg" && !asked_for && !software_emulation_allowed() {
        return Err(VmmError::invalid(windows_emulation_message(
            guest,
            Arch::host(),
        )));
    }
    Ok(())
}

impl std::fmt::Debug for QemuState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QemuState")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("arch", &self.arch)
            .field("os", &self.os)
            .field("disk", &self.disk)
            .field("disk_format", &self.disk_format)
            .field("install_iso", &self.install_iso)
            .field("seed_iso", &self.seed_iso)
            .field("firmware", &self.firmware)
            .field("cpus", &self.cpus)
            .field("memory_mb", &self.memory_mb)
            .field("ports", &self.ports)
            .field("vnc_display", &self.vnc_display)
            .field("qmp_port", &self.qmp_port)
            .field("qmp_socket", &self.qmp_socket)
            .field(
                "vnc_password",
                &self.vnc_password.as_ref().map(|_| "<redacted>"),
            )
            .field("pid", &self.pid)
            .field("process_id", &self.process_id)
            .field("accel", &self.accel)
            .field("ssh", &self.ssh)
            .field("restrict_network", &self.restrict_network)
            .field("egress", &self.egress)
            .field("network", &self.network)
            .field("netns", &self.netns)
            .field("pasta_pid", &self.pasta_pid)
            .field("gateway_control", &self.gateway_control)
            .field("extra_args", &self.extra_args)
            .field("snapshots", &self.snapshots)
            .field("paused", &self.paused)
            .field("source", &self.source)
            .field("created_at", &self.created_at)
            .field("gpu", &self.gpu)
            .field("restore_from", &self.restore_from)
            .field("memory", &self.memory)
            .field("last_start", &self.last_start)
            .field("free_page_reporting", &self.free_page_reporting)
            .field("ram_file", &self.ram_file)
            .field("headless", &self.headless)
            .field("shared_memory", &self.shared_memory)
            .field("pinned", &self.pinned)
            .field("bulk", &self.bulk)
            .field("tpm", &self.tpm)
            .finish()
    }
}

/// Windows 11 on ARM: the guest that needs Secure Boot firmware and a TPM.
fn is_windows_arm(os: GuestOs, arch: Arch) -> bool {
    os == GuestOs::Windows && arch == Arch::Aarch64
}

/// Whether the guest gets a virtual TPM. Windows on ARM does, except on a Mac:
/// Hypervisor.framework (HVF) cannot map the TPM's MMIO window (QEMU stops with
/// `HV_BAD_ARGUMENT` in hvf-all.c), so there the unattended install bypasses
/// the TPM check instead (`BypassTPMCheck`) and the guest runs without one.
fn wants_tpm(os: GuestOs, arch: Arch, host_os: host::HostOs) -> bool {
    is_windows_arm(os, arch) && host_os != host::HostOs::Macos
}

/// Whether this host can run a Windows-on-ARM guest.
fn windows_arm_host(os: GuestOs, guest: Arch, host: Arch, host_os: host::HostOs) -> Result<()> {
    if !is_windows_arm(os, guest) {
        return Ok(());
    }
    if host != Arch::Aarch64 {
        return Err(VmmError::invalid(format!(
            "Windows on ARM guests need an arm64 host (Apple silicon, or arm64 Linux with KVM); this host is {host}"
        )));
    }
    if host_os == host::HostOs::Windows {
        return Err(VmmError::invalid(
            "Windows on ARM guests need swtpm for their TPM, which runs on macOS and Linux hosts only",
        ));
    }
    Ok(())
}

/// Windows 11 needs 4 GB; `cua-vmm` cannot tell the 2048 MB default from an
/// explicit 2048, so a smaller ask is raised.
fn guest_memory_mb(os: GuestOs, arch: Arch, asked: u64) -> u64 {
    if is_windows_arm(os, arch) {
        asked.max(4096)
    } else {
        asked
    }
}

/// A TPM VM's state cannot follow `what`: refuse before anything changes.
fn refuse_tpm(st: &QemuState, what: &str) -> Result<()> {
    if st.tpm {
        return Err(VmmError::invalid(format!(
            "'{}' has a TPM, whose state cannot follow {what}; stop it first",
            st.name
        )));
    }
    Ok(())
}

/// What `qemu` (a `qemu-system-*` binary) offers for virgl on this host:
/// its GL device and headless EGL display, and a DRM render node. Nothing is
/// probed off Linux (no macOS QEMU build has a headless GL display).
pub async fn virgl_host(qemu: &std::path::Path) -> crate::gpu::VirglHost {
    if std::env::consts::OS != "linux" {
        return crate::gpu::VirglHost::default();
    }
    let help = |what: &'static str| {
        let qemu = qemu.to_path_buf();
        async move {
            let out = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                tokio::process::Command::new(qemu)
                    .args([what, "help"])
                    .stdin(std::process::Stdio::null())
                    .kill_on_drop(true)
                    .output(),
            )
            .await;
            match out {
                Ok(Ok(o)) => String::from_utf8_lossy(&o.stdout).into_owned(),
                _ => String::new(),
            }
        }
    };
    let render_node = std::fs::read_dir("/dev/dri").ok().and_then(|rd| {
        let mut nodes: Vec<String> = rd
            .flatten()
            .map(|e| e.path().display().to_string())
            .filter(|p| p.contains("renderD"))
            .collect();
        nodes.sort();
        nodes.into_iter().next()
    });
    crate::gpu::VirglHost {
        gl_device: help("-device").await.contains("virtio-gpu-gl-pci"),
        egl_headless: help("-display").await.contains("egl-headless"),
        render_node,
    }
}

impl QemuState {
    /// The process of this VM of the runtime with state root `root`.
    pub fn process(&self, root: &Path) -> Found {
        process::find(self.pid, self.process_id.as_ref(), |pid| {
            let argv = process::argv(pid)?;
            Some(is_qemu_of(&argv, pid, root, &self.run_dir(root)))
        })
    }

    fn set_process(&mut self, id: Option<ProcId>) {
        self.pid = id.as_ref().map(|p| p.pid);
        self.process_id = id;
    }

    /// The directory a VM runs in (where its pidfiles and `tpm/` live). A
    /// checkpoint's or base's disk lives in a shared store, so those use
    /// their entry.
    fn run_dir(&self, root: &Path) -> PathBuf {
        match self.kind {
            EntryKind::Instance => self.disk.parent().map(Path::to_path_buf),
            EntryKind::Base | EntryKind::Checkpoint => None,
        }
        .unwrap_or_else(|| root.join(&self.name))
    }
}

/// Where [`replace_file`] makes the next `path`.
fn unfinished(path: &Path) -> PathBuf {
    let mut new = path.as_os_str().to_os_string();
    new.push(".new");
    new.into()
}

/// Replaces file `path` by the one `make` writes (at the path it is given), in
/// one step: whatever interrupts it, `path` is the file before or the finished
/// new one. On an error it is the file before.
async fn replace_file(path: &Path, make: impl AsyncFnOnce(&Path) -> Result<()>) -> Result<()> {
    let new = unfinished(path);
    // One that was cut short.
    let _ = std::fs::remove_file(&new);
    let made = async {
        make(&new).await?;
        host::sync_file(&new)?;
        std::fs::rename(&new, path)?;
        Ok(())
    }
    .await;
    match made {
        Ok(()) => {
            // Done, whether or not its directory can be synced.
            if let Err(e) = host::sync_parent(path) {
                tracing::warn!(file = %path.display(), error = %e, "a replaced file was not synced");
            }
        }
        Err(_) => {
            let _ = std::fs::remove_file(&new);
        }
    }
    made
}

/// Whether process `pid`, whose arguments are `argv`, is the QEMU that runs
/// in `dir` under state root `root`: its pid file is the one in `dir`. A
/// claimed pool member keeps the arguments it was started with, which name
/// the directory it had; its alias ([`RUN_LINKS`]) or the pid file that moved
/// along tells it from other members.
fn is_qemu_of(argv: &[String], pid: u32, root: &Path, dir: &Path) -> bool {
    let same = |a: &Path, b: &Path| {
        a == b
            || std::fs::canonicalize(a)
                .is_ok_and(|a| std::fs::canonicalize(b).is_ok_and(|b| a == b))
    };
    let started_in = argv
        .iter()
        .position(|a| a == "-pidfile")
        .and_then(|i| argv.get(i + 1))
        .and_then(|p| Path::new(p).parent());
    let Some(started_in) = started_in.filter(|_| process::runs(argv, "qemu-system-")) else {
        return false;
    };
    if same(started_in, dir) {
        return true;
    }
    let member = started_in.file_name().and_then(|n| n.to_str());
    let Some(member) = member.filter(|m| is_pool_member(m)) else {
        return false;
    };
    let pid_file = || {
        std::fs::read_to_string(dir.join("qemu.pid"))
            .is_ok_and(|s| s.trim().parse::<u32>() == Ok(pid))
    };
    started_in.parent().is_some_and(|r| same(r, root))
        && !started_in.exists()
        && (same(&root.join(RUN_LINKS).join(member), dir) || pid_file())
}

/// The QEMU backend.
pub struct QemuRuntime {
    cfg: QemuConfig,
    lock: Mutex<()>,
    /// One lock per VM name (see [`Self::own`]).
    vm_locks: std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Serializes recording golden snapshots.
    golden_lock: Mutex<()>,
    /// VMs admitted whose launch has not finished (within
    /// [`crate::density::SETTLE`]).
    pending: std::sync::Mutex<Vec<crate::density::Pending>>,
    /// Layer collections asked for / done (see `collect_layers`).
    gc_asked: std::sync::atomic::AtomicU64,
    gc_done: Mutex<u64>,
    /// Layer collections actually run.
    gc_runs: std::sync::atomic::AtomicU64,
}

const LAYERS: &str = "_layers";

/// How long a layer collection waits for the disks being made (a live fork
/// or checkpoint takes as long as writing the VM's memory).
const GC_WAIT: Duration = Duration::from_secs(5);

/// Directory (under the VM root) of stable paths for running warm-pool
/// members. A pool member's QEMU opens its disk, seed and varstore through
/// `_run/<member>/...`, a symlink to the member's directory that a claim
/// re-points after renaming the directory.
///
/// QEMU keeps its image files open across a rename, but a migration to a
/// file (checkpoint, fork, snapshot of a running Space) ends by inactivating
/// the block layer, and file-posix then re-opens each image by the path it
/// was started with. With the old path gone that fails
/// (`bdrv_inactivate_all() failed (-1)`), so every claimed pool member
/// would be unable to checkpoint or fork while running.
const RUN_LINKS: &str = "_run";

impl QemuRuntime {
    /// Serializes whatever starts, stops, saves or copies VM `name`. Whoever
    /// saves a VM's state loads it under this lock, or it writes back what
    /// another task has changed since. Taken before `self.lock`, never while
    /// holding it, and never while holding another VM lock ([`Self::own_both`]
    /// takes two).
    async fn own(&self, name: &str) -> Owner {
        let lock = {
            let mut locks = self.vm_locks.lock().unwrap_or_else(|e| e.into_inner());
            locks.retain(|_, l| Arc::strong_count(l) > 1);
            locks.entry(name.to_string()).or_default().clone()
        };
        Arc::new(lock.lock_owned().await)
    }

    /// [`Self::own`] for two VMs, in an order all who need two agree on.
    async fn own_both(&self, a: &str, b: &str) -> (Owner, Option<Owner>) {
        let first = self.own(a.min(b)).await;
        let second = match a == b {
            true => None,
            false => Some(self.own(a.max(b)).await),
        };
        (first, second)
    }

    pub fn new(cfg: QemuConfig) -> Self {
        Self {
            cfg,
            lock: Mutex::new(()),
            vm_locks: Default::default(),
            golden_lock: Mutex::new(()),
            pending: Default::default(),
            gc_asked: Default::default(),
            gc_done: Mutex::new(0),
            gc_runs: Default::default(),
        }
    }

    pub fn with_defaults() -> Self {
        Self::new(QemuConfig::default())
    }

    pub fn config(&self) -> &QemuConfig {
        &self.cfg
    }

    /// Shared deletion body once `owner` is held and `st` is loaded.
    async fn delete_owned(&self, name: &str, owner: Owner, st: QemuState) -> Result<()> {
        // A fork made but not started yet restores this checkpoint's memory.
        if st.kind == EntryKind::Checkpoint {
            let dir = self.dir(name);
            if let Some(f) = self.all_states()?.into_iter().find(|f| {
                f.restore_from
                    .as_ref()
                    .is_some_and(|r| !r.golden && r.dir == dir)
            }) {
                return Err(VmmError::invalid(format!(
                    "checkpoint '{name}' is still needed by fork '{}', which has not started yet; \
                     start or delete it first",
                    f.name
                )));
            }
        }
        // Checkpoints and bases may be in use by forks being staged, so they
        // are removed under the runtime lock as a whole.
        if st.kind != EntryKind::Instance {
            let _g = self.lock.lock().await;
            let mut st = self.load(name)?;
            self.force_stop(&mut st, Duration::ZERO).await?;
            std::fs::remove_dir_all(self.dir(name))?;
            drop(_g);
            drop(owner);
            self.collect_layers().await;
            return Ok(());
        }
        // Stopping a VM waits on its own process, so it runs outside the
        // runtime lock and deletes of many VMs overlap.
        let mut st = st;
        self.force_stop(&mut st, Duration::ZERO).await?;
        {
            let _g = self.lock.lock().await;
            // A fork that never started leaves its staged stream behind.
            if let Some(snap) = st.restore_from.as_ref().filter(|s| s.one_shot) {
                let _ = std::fs::remove_file(snap.state());
            }
            std::fs::remove_dir_all(self.dir(name))?;
            // The network gateway's socket folder (macOS).
            let _ = std::fs::remove_dir_all(gateway_run_dir(&self.dir(name)));
        }
        drop(owner);
        self.collect_layers().await;
        Ok(())
    }

    fn dir(&self, name: &str) -> PathBuf {
        self.cfg.root.join(name)
    }

    /// The stable path alias of pool member `member` ([`RUN_LINKS`]).
    fn run_link(&self, member: &str) -> PathBuf {
        self.cfg.root.join(RUN_LINKS).join(member)
    }

    /// Points `member`'s stable alias at `target`, atomically (a running
    /// QEMU may re-open through it at any moment). Where there are no
    /// symlinks (Windows hosts) there is no alias and this does nothing.
    fn point_alias(&self, member: &str, target: &Path) -> Result<()> {
        #[cfg(unix)]
        {
            let link = self.run_link(member);
            let tmp = link.with_file_name(format!(".{member}.new"));
            std::fs::create_dir_all(self.cfg.root.join(RUN_LINKS))?;
            let _ = std::fs::remove_file(&tmp);
            std::os::unix::fs::symlink(target, &tmp)?;
            std::fs::rename(&tmp, &link)?;
        }
        #[cfg(not(unix))]
        let _ = (member, target);
        Ok(())
    }

    /// Removes aliases that point at `dir` (its QEMU is gone) and any whose
    /// target no longer exists.
    fn drop_aliases(&self, dir: Option<&Path>) {
        let Ok(rd) = std::fs::read_dir(self.cfg.root.join(RUN_LINKS)) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            let to_dir = dir.is_some_and(|d| std::fs::read_link(&p).is_ok_and(|t| t == d));
            if to_dir || !p.exists() {
                let _ = std::fs::remove_file(&p);
            }
        }
    }

    fn state_path(&self, name: &str) -> PathBuf {
        self.dir(name).join("state.json")
    }

    fn layers_dir(&self) -> PathBuf {
        self.cfg.root.join(LAYERS)
    }

    /// Load persisted state for `name`. Nothing is ever saved under a name
    /// that is not one ([`validate_name`]), so such a name is not found: it
    /// must not lead to a state file, and what is done with it, elsewhere on
    /// the host.
    pub fn load(&self, name: &str) -> Result<QemuState> {
        validate_name(name).map_err(|_| VmmError::NotFound(name.to_string()))?;
        self.read_state(name)
    }

    /// The state in directory entry `name` of the root, whatever it is called
    /// (a scan of what is there).
    fn read_state(&self, name: &str) -> Result<QemuState> {
        let p = self.state_path(name);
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

    /// Makes the state root, for its owner only: below it are guests' memory
    /// and disks.
    fn make_root(&self) -> Result<()> {
        Ok(host::private_dir(&self.cfg.root)?)
    }

    fn save(&self, st: &QemuState) -> Result<()> {
        self.make_root()?;
        std::fs::create_dir_all(self.dir(&st.name))?;
        host::write_private(&self.state_path(&st.name), &serde_json::to_vec_pretty(st)?)?;
        Ok(())
    }

    /// [`Self::save`], and a power loss right after does not bring the state
    /// before it back.
    fn save_durable(&self, st: &QemuState) -> Result<()> {
        self.save(st)?;
        host::sync_parent(&self.state_path(&st.name))?;
        Ok(())
    }

    /// The configuration an instance first booted with (its environment,
    /// command and raw cloud-init), kept private beside its disk so that a
    /// resize boots it the same way (a different environment is a different
    /// cloud-init instance).
    fn record_boot_config(dir: &Path, spec: &StartSpec) -> Result<()> {
        let cfg = BootConfig {
            env: spec.env.clone(),
            command: spec.command.clone(),
            cloud_init_user_data: spec.cloud_init_user_data.clone(),
        };
        host::write_private(&dir.join(BOOT_CONFIG), &serde_json::to_vec(&cfg)?)?;
        Ok(())
    }

    fn read_boot_config(dir: &Path) -> BootConfig {
        std::fs::read(dir.join(BOOT_CONFIG))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    fn is_running(&self, st: &QemuState) -> bool {
        st.process(&self.cfg.root).running()
    }

    /// Whether `st` runs, or an error when that cannot be told: a second QEMU
    /// must not open the disk of one that does.
    fn known_running(&self, st: &QemuState) -> Result<bool> {
        match st.process(&self.cfg.root) {
            Found::Ours(_) => Ok(true),
            Found::Gone => Ok(false),
            Found::Unverified(pid) => Err(process::unverified(&st.name, pid)),
        }
    }

    fn status_of(&self, st: &QemuState) -> Status {
        match st.kind {
            EntryKind::Base | EntryKind::Checkpoint => Status::Stopped,
            EntryKind::Instance if self.is_running(st) => {
                if st.paused {
                    Status::Paused
                } else {
                    Status::Running
                }
            }
            EntryKind::Instance => Status::Stopped,
        }
    }

    /// Locate (or, when allowed, install) `qemu-system-<arch>`.
    /// virgl GPU acceleration on this host ([`crate::gpu::qemu_support`]).
    pub async fn gpu_support(&self) -> crate::gpu::GpuSupport {
        let arch = crate::types::Arch::host();
        let host = match host::which(&format!("qemu-system-{}", arch.qemu())) {
            Some(bin) => virgl_host(&bin).await,
            None => crate::gpu::VirglHost::default(),
        };
        crate::gpu::qemu_support(std::env::consts::OS, &host)
    }

    pub async fn binary(&self, arch: Arch) -> Result<PathBuf> {
        let name = format!("qemu-system-{}", arch.qemu());
        // `runtime.vm_path` (with `runtime.vm = system`), when it is this
        // arch's QEMU.
        if let Some(p) = crate::kinds::configured_bin(crate::kinds::RuntimeKind::Vm)
            .filter(|p| p.file_name().is_some_and(|n| n == name.as_str()))
        {
            return Ok(p);
        }
        if let Some(p) = host::which(&name) {
            return Ok(p);
        }
        if self.cfg.allow_install {
            install_qemu().await?;
            if let Some(p) = host::which(&name) {
                return Ok(p);
            }
        }
        Err(VmmError::missing(
            name,
            format!(
                "install QEMU (macOS: `brew install qemu`; {}) or enable allow_install to let cua provision it",
                QemuPackageManager::linux_hint()
            ),
        ))
    }

    /// `qemu-system-<arch>` and `qemu-img` are on this host (installed
    /// first when allowed), checked before a new instance pulls anything.
    async fn ensure_tools(&self, arch: Arch) -> Result<()> {
        let os = host::HostOs::current();
        if missing_tools(arch, os, host::which).is_none() {
            return Ok(());
        }
        if self.cfg.allow_install {
            install_qemu().await?;
        }
        missing_tools(arch, os, host::which).map_or(Ok(()), Err)
    }

    fn accel_for(&self, arch: Arch, kvm: &std::io::Result<()>) -> Result<String> {
        self.accel_for_with(arch, kvm, host::sudo_available)
    }

    fn accel_for_with(
        &self,
        arch: Arch,
        kvm: &std::io::Result<()>,
        sudo: impl Fn() -> bool,
    ) -> Result<String> {
        self.accel_for_policy(arch, kvm, sudo, kvm_required())
    }

    /// `require_kvm`: a same-architecture guest on Linux must get KVM, so
    /// software emulation (TCG) is an error rather than a slow fallback.
    fn accel_for_policy(
        &self,
        arch: Arch,
        kvm: &std::io::Result<()>,
        sudo: impl Fn() -> bool,
        require_kvm: bool,
    ) -> Result<String> {
        if let Some(accel) = &self.cfg.accel {
            return Ok(accel.clone());
        }
        let accel = host::qemu_accel_with(host::HostOs::current(), arch, kvm, sudo, |message| {
            tracing::warn!("{message}")
        })?;
        if require_kvm
            && accel == "tcg"
            && arch == Arch::host()
            && host::HostOs::current() == host::HostOs::Linux
        {
            let why = match kvm {
                Err(e) => host::kvm_hint(e),
                Ok(()) => "KVM is not usable".to_string(),
            };
            return Err(VmmError::missing(
                "KVM",
                format!("{KVM_REQUIRED_ENV} is set, so TCG emulation is refused: {why}"),
            ));
        }
        if let Err(e) = kvm
            && accel == "tcg"
            && arch == Arch::host()
        {
            tracing::warn!("{}", host::kvm_hint(e));
        }
        Ok(accel.to_string())
    }

    /// The chain of `disk`, admitted: one of this runtime's, or an image.
    /// Checked before a QEMU tool opens it, also when an earlier version of
    /// cua (which did not check images) made the VM.
    fn disk_chain(&self, disk: &Path, within: Option<&[PathBuf]>) -> Result<Vec<AdmittedDisk>> {
        disk_image::managed_chain(
            disk,
            &disk_image::ManagedDirs {
                root: &self.cfg.root,
                imported: &self.cfg.root.join(export::IMPORTED),
                within,
            },
        )
    }

    /// `disk` (a VM's, a checkpoint's, a base's) with its whole backing
    /// chain checked.
    pub fn admitted_disk(&self, disk: &Path) -> Result<AdmittedDisk> {
        Ok(self.disk_chain(disk, None)?.swap_remove(0))
    }

    /// Checks the disks `st` is about to run with, against the formats its
    /// state names.
    fn check_drives(&self, st: &QemuState) -> Result<()> {
        let mut drives = vec![(&st.disk, &st.disk_format)];
        if let Firmware::UefiPflash {
            vars, vars_format, ..
        } = &st.firmware
        {
            drives.push((vars, vars_format));
        }
        for (path, format) in drives {
            let disk = self.admitted_disk(path)?;
            if disk.format().as_str() != format {
                return Err(VmmError::Refused(format!(
                    "disk image {} is refused: it is {}, but '{}' records it as {format}",
                    path.display(),
                    disk.format().as_str(),
                    st.name
                )));
            }
        }
        Ok(())
    }

    async fn resolve_source(
        &self,
        image: &ImageSource,
        arch: Arch,
        creds: Option<&RegistryCredentials>,
    ) -> Result<AdmittedDisk> {
        match image {
            ImageSource::Disk { path } => {
                if !path.exists() {
                    return Err(VmmError::invalid(format!(
                        "disk {} does not exist",
                        path.display()
                    )));
                }
                AdmittedDisk::admit(path)
            }
            ImageSource::Oci { reference } => match &self.cfg.resolver {
                // Credentials only for the image's own registry.
                Some(r) => {
                    let creds = creds
                        .map(|c| c.bound_to(reference))
                        .filter(|c| c.applies_to(&registry_of(reference)));
                    let disk = r
                        .resolve_with_credentials(reference, arch, creds.as_ref())
                        .await?;
                    AdmittedDisk::admit(&disk)
                }
                None => Err(VmmError::invalid(format!(
                    "cannot boot OCI reference '{reference}' under QEMU without a DiskResolver \
                     (use cua-image's ContainerDiskResolver)"
                ))),
            },
            ImageSource::Existing => Err(VmmError::invalid(
                "ImageSource::Existing has no source disk",
            )),
        }
    }

    /// Firmware for a new instance. aarch64 always boots UEFI. On x86 an
    /// explicit preference wins (an image's `firmware`); otherwise
    /// UEFI for Windows and SeaBIOS for everything else (KubeVirt's default
    /// for containerDisks).
    async fn setup_firmware(
        &self,
        dir: &Path,
        arch: Arch,
        os: GuestOs,
        want: Option<BootFirmware>,
    ) -> Result<Firmware> {
        let needs_uefi = arch == Arch::Aarch64
            || match want {
                Some(f) => f == BootFirmware::Efi,
                None => os == GuestOs::Windows,
            };
        if !needs_uefi {
            return Ok(Firmware::Bios);
        }
        let bin = self.binary(arch).await?;
        let windows_arm = is_windows_arm(os, arch);
        let cua_dir = host::cua_home().join("firmware").join("aavmf");
        let override_dir = std::env::var_os(firmware::AAVMF_DIR_ENV)
            .filter(|d| !d.is_empty())
            .map(PathBuf::from);
        let fw = (if windows_arm {
            let real = std::fs::canonicalize(&bin).unwrap_or_else(|_| bin.clone());
            let dirs = firmware::windows_arm_dirs(override_dir.as_deref(), &cua_dir, &bin, &real);
            firmware::find_windows_arm(&dirs, |p| p.is_file()).or_else(|| {
                // No pair with Microsoft's Secure Boot keys (Homebrew's QEMU
                // ships none): the generic edk2 firmware boots Windows on ARM
                // as well. The unattended image build bypasses the Secure Boot
                // and TPM checks of Setup, and an installed Windows does not
                // insist on Secure Boot. An explicit directory is honoured.
                if override_dir.is_some() {
                    return None;
                }
                let generic = firmware::find_uefi(arch, &bin);
                if generic.is_some() {
                    tracing::info!(
                        "no Secure Boot firmware pair for Windows on ARM; using the generic UEFI firmware"
                    );
                }
                generic
            })
        } else {
            firmware::find_uefi(arch, &bin)
        })
        .ok_or_else(|| {
            VmmError::missing(
                format!("UEFI firmware for {arch}"),
                if let (true, Some(dir)) = (windows_arm, &override_dir) {
                    format!(
                        "{}={} does not hold AAVMF_CODE.secboot.fd and AAVMF_VARS.ms.fd",
                        firmware::AAVMF_DIR_ENV,
                        dir.display()
                    )
                } else if windows_arm {
                    format!(
                        "Windows on ARM needs a Secure Boot UEFI pair, AAVMF_CODE.secboot.fd and \
                         AAVMF_VARS.ms.fd (Debian's qemu-efi-aarch64 package has them): put both \
                         in {} or set {} to their directory; see \
                         https://cua.ai/docs/cua-sdk/guides/local-runtimes#windows-on-arm",
                        cua_dir.display(),
                        firmware::AAVMF_DIR_ENV
                    )
                } else {
                    format!(
                        "install edk2 (Homebrew qemu ships it; {})",
                        QemuPackageManager::linux_hint()
                    )
                },
            )
        })?;
        match fw.vars_template {
            Some(tpl) => {
                let vars = dir.join("efivars.qcow2");
                if !vars.exists() {
                    img::raw_to_qcow2(&tpl, &vars).await?;
                }
                Ok(Firmware::UefiPflash {
                    code: fw.code,
                    vars,
                    vars_format: "qcow2".into(),
                })
            }
            None => Ok(Firmware::UefiBios { code: fw.code }),
        }
    }

    /// Create the on-disk instance (overlay + firmware), not started.
    async fn create_instance(
        &self,
        name: &str,
        backing: Option<&AdmittedDisk>,
        install_iso: Option<PathBuf>,
        spec_like: &StartSpec,
        source: Option<String>,
    ) -> Result<QemuState> {
        crate::disk::ensure_space(
            &self.cfg.root,
            backing.map_or(crate::disk::VM_CREATE_ESTIMATE, |_| crate::disk::GIB),
            &format!("create VM {name}"),
        )?;
        self.make_root()?;
        let dir = self.dir(name);
        // Atomic creation so a concurrent process creating the same VM name
        // cannot collide with or have its directory deleted by `DirGuard`.
        match std::fs::create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(VmmError::AlreadyExists(name.to_string()));
            }
            Err(e) => return Err(e.into()),
        }
        // A create dropped mid-way (its client cancelled) runs neither arm
        // below: the directory it made goes with the future, or a disk with
        // no state file stays where nothing lists or deletes it.
        let mut made = DirGuard(Some(dir.clone()));
        let arch = spec_like.effective_arch();
        let disk = dir.join("disk.qcow2");
        let res: Result<QemuState> = async {
            let made = match backing {
                Some(b) => img::create_overlay(b, &disk).await?,
                None => img::create_blank(&disk, spec_like.disk_size_gb.unwrap_or(32)).await?,
            };
            if let Some(gb) = spec_like.disk_size_gb {
                img::grow_to(&made, gb).await?;
            }
            let (os, want) = boot_hints(backing, arch, spec_like).await;
            let firmware = self.setup_firmware(&dir, arch, os, want).await?;
            let tpm = wants_tpm(os, arch, host::HostOs::current());
            if tpm {
                std::fs::create_dir_all(dir.join("tpm"))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(
                        dir.join("tpm"),
                        std::fs::Permissions::from_mode(0o700),
                    )?;
                }
            }
            Ok(QemuState {
                name: name.to_string(),
                kind: EntryKind::Instance,
                arch,
                os,
                disk: disk.clone(),
                disk_format: "qcow2".into(),
                install_iso,
                seed_iso: None,
                firmware,
                cpus: spec_like.cpus,
                memory_mb: spec_like.memory_mb,
                ports: BTreeMap::new(),
                vnc_display: None,
                qmp_port: None,
                qmp_socket: None,
                vnc_password: None,
                pid: None,
                process_id: None,
                accel: String::new(),
                ssh: spec_like.ssh.clone(),
                restrict_network: spec_like.restrict_network,
                egress: None,
                network: None,
                netns: false,
                pasta_pid: None,
                gateway_control: None,
                extra_args: spec_like.extra_args.clone(),
                snapshots: Vec::new(),
                paused: false,
                source,
                created_at: host::now_secs(),
                gpu: spec_like.gpu.clone(),
                restore_from: None,
                memory: None,
                last_start: None,
                free_page_reporting: false,
                ram_file: None,
                headless: false,
                shared_memory: spec_like.forkable,
                pinned: false,
                bulk: false,
                tpm,
                create_id: spec_like
                    .labels
                    .get(LABEL_CREATE)
                    .filter(|v| !v.is_empty())
                    .cloned(),
            })
        }
        .await;
        let st = res?;
        self.save(&st)?;
        made.0 = None;
        Ok(st)
    }

    /// Write the cloud-init seed for this run: SSH key and/or raw user-data,
    /// plus the guest environment (the spacesd token) for Linux guests.
    async fn write_seed(&self, st: &mut QemuState, spec: &StartSpec) -> Result<()> {
        // A resize boots the VM as the same cloud-init instance it already is:
        // its seed stays as it was (a new one is a new instance, which
        // rewrites the guest's host keys and token).
        if spec.labels.contains_key(KEEP_SEED_LABEL)
            && st.seed_iso.as_ref().is_some_and(|p| p.exists())
        {
            return Ok(());
        }
        if let Some(mut seed) = crate::cloudinit::seed_for_spec(&st.name, spec)? {
            // A guest that boots (anonymous RAM) gets the balloon where it
            // is on: let it report small free blocks too.
            if self.cfg.free_page_reporting && spec.os == GuestOs::Linux {
                seed = seed.with_part(PAGE_REPORTING_PART);
            }
            let path = self.dir(&st.name).join("seed.iso");
            seed.write_iso(&path)?;
            st.seed_iso = Some(path);
        }
        Ok(())
    }

    /// Launch QEMU for an instance entry (or a golden snapshot being
    /// recorded, which is not an entry: `persist` false) in the directory
    /// holding its disk. With `boot.incoming` the VM waits paused for its
    /// state ([`QmpClient::migrate_from_file`]).
    async fn launch(
        &self,
        st: &mut QemuState,
        spec: &StartSpec,
        boot: Boot,
        persist: bool,
    ) -> Result<()> {
        self.check_drives(st)?;
        windows_arm_host(st.os, st.arch, Arch::host(), host::HostOs::current())?;
        let floored;
        let spec = if guest_memory_mb(st.os, st.arch, spec.memory_mb) > spec.memory_mb {
            tracing::info!(
                sandbox = %st.name,
                asked = spec.memory_mb,
                "Windows 11 needs 4 GB; giving the VM 4096 MB"
            );
            floored = StartSpec {
                memory_mb: guest_memory_mb(st.os, st.arch, spec.memory_mb),
                ..spec.clone()
            };
            &floored
        } else {
            spec
        };
        self.admit_waiting(
            &st.name,
            spec.cpus,
            spec.memory_mb,
            admission_file(&boot.memory),
        )
        .await?;
        let res = self.launch_admitted(st, spec, boot, persist).await;
        if res.is_err() {
            self.release(&st.name);
        }
        res
    }

    /// [`Self::admit`], waiting (up to [`crate::density::SETTLE`]) while the
    /// only thing in the way is the memory VMs still launching are expected
    /// to take: a burst of creates then runs in waves as the first ones
    /// finish booting, instead of failing the ones past the limit. A refusal
    /// that would stand with those VMs counted at nothing (the host really is
    /// full, or out of CPUs) is returned at once.
    async fn admit_waiting(
        &self,
        name: &str,
        vcpus: u32,
        memory_mb: u64,
        shared: Option<PathBuf>,
    ) -> Result<()> {
        let deadline = std::time::Instant::now() + crate::density::SETTLE;
        loop {
            match self.admit_inner(name, vcpus, memory_mb, shared.clone()) {
                Err((_, true)) if std::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Err((e, transient)) => {
                    if transient {
                        tracing::warn!(name, %e, "VM not admitted after waiting for launching VMs");
                    }
                    return Err(e);
                }
                Ok(()) => return Ok(()),
            }
        }
    }

    #[cfg(test)]
    fn admit(&self, name: &str, vcpus: u32, memory_mb: u64, shared: Option<PathBuf>) -> Result<()> {
        self.admit_inner(name, vcpus, memory_mb, shared)
            .map_err(|(e, _)| e)
    }

    /// Admits a VM of `vcpus` and `memory_mb` (mapping `shared`, a snapshot
    /// RAM file) on this host now, or says why it does not fit
    /// ([`crate::density`]) and whether it would fit once the VMs still
    /// launching have settled. An admitted VM counts as pending until its
    /// launch finishes.
    fn admit_inner(
        &self,
        name: &str,
        vcpus: u32,
        memory_mb: u64,
        shared: Option<PathBuf>,
    ) -> std::result::Result<(), (VmmError, bool)> {
        // Measure before taking the lock: reading every running VM takes time
        // that grows with their number, and creates must not queue behind it.
        // VMs admitted meanwhile are in `pending`, which `decide` counts.
        let usage = self.measure_vms(Some(name));
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        pending.retain(|p| p.at.elapsed() < crate::density::SETTLE && p.name != name);
        let shared_file_mb = shared
            .as_deref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map_or(0, |m| (m.len() >> 20).min(memory_mb));
        let req = crate::density::Request {
            name: name.to_string(),
            vcpus,
            memory_mb,
            shared_file: shared,
            shared_file_mb,
        };
        match crate::density::decide(&self.cfg.density, &usage, &pending, &req) {
            Ok(a) => {
                pending.push(crate::density::Pending {
                    name: name.to_string(),
                    vcpus,
                    expected_mb: a.expected_mb,
                    at: std::time::Instant::now(),
                    shared_file: req.shared_file.clone(),
                    shared_file_mb: req.shared_file_mb,
                });
                Ok(())
            }
            Err(why) => {
                let transient = !pending.is_empty()
                    && crate::density::decide(&self.cfg.density, &usage, &[], &req).is_ok();
                let totals = crate::density::pending_totals(&usage, &pending);
                // A refusal that only waits for launching VMs to settle is
                // retried every 200 ms; say so once it is final.
                if transient {
                    tracing::debug!(name, %why, "VM waits for launching VMs to settle");
                } else {
                    tracing::warn!(
                        name,
                        %why,
                        running = usage.vms.len(),
                        private_mb = usage.vms.iter().map(|v| v.private_mb).sum::<u64>(),
                        shared_mb = usage.shared_mb(),
                        pending = pending.len(),
                        pending_mb = totals.mb,
                        "VM not admitted"
                    );
                }
                Err((VmmError::HostCapacity(why.0), transient))
            }
        }
    }

    /// `name` no longer holds back other VMs as pending: its launch
    /// finished (it counts at what it measures), or it is gone or failed.
    fn release(&self, name: &str) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|p| p.name != name);
    }

    /// The running VMs of this runtime (and the RAM files they map),
    /// measured, leaving out `except`.
    fn measure_vms(&self, except: Option<&str>) -> crate::density::Usage {
        let vms: Vec<_> = self
            .all_states()
            .unwrap_or_default()
            .into_iter()
            .filter(|st| st.kind == EntryKind::Instance && Some(st.name.as_str()) != except)
            .filter_map(|st| {
                let Found::Ours(vm) = st.process(&self.cfg.root) else {
                    return None;
                };
                Some((st.name, vm.pid, st.cpus, st.memory_mb, st.ram_file))
            })
            .collect();
        crate::density::measure(&vms)
    }

    /// What this runtime's VMs use now, with the VMs admitted but not yet
    /// settled, and the limits they are held to.
    pub fn density(&self) -> Density {
        let pending: Vec<crate::density::Pending> = {
            let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            p.retain(|p| p.at.elapsed() < crate::density::SETTLE);
            p.clone()
        };
        let usage = self.measure_vms(None);
        Density {
            headroom_mb: crate::density::headroom_mb(&self.cfg.density, &usage, &pending),
            typical_vm_mb: crate::density::typical_vm_mb(&usage, &pending),
            config: self.cfg.density.clone(),
            usage,
            pending,
        }
    }

    async fn launch_admitted(
        &self,
        st: &mut QemuState,
        spec: &StartSpec,
        boot: Boot,
        persist: bool,
    ) -> Result<()> {
        // Ports are leased inside one process, but another daemon (or any
        // program) can still take a probed port before QEMU binds it. That
        // failure is QEMU exiting at once on a bind error, so re-pick
        // fresh ports and launch again. A KVM guest whose vCPU never starts
        // is retried once under TCG.
        let mut attempt = 1;
        let mut boot = boot;
        loop {
            match self
                .launch_once(st, spec, boot.clone(), persist, false)
                .await
            {
                Err(VmmError::Command { stderr, .. })
                    if attempt < LAUNCH_PORT_ATTEMPTS && is_port_conflict(&stderr) =>
                {
                    let run_dir = self.run_dir(st);
                    Self::end_netns(st, &self.cfg.root, &run_dir).await;
                    st.set_process(None);
                    tracing::warn!(sandbox = %st.name, attempt, "host port taken before qemu bound it; retrying");
                    attempt += 1;
                    // A cold boot that wanted its last run's ports (a resize)
                    // takes fresh ones rather than failing; a memory restore
                    // moving the same VM into a new process keeps trying them.
                    if !boot.incoming {
                        boot.keep_ports = false;
                    }
                }
                // The forwarder could not join the namespace: it is off
                // now, so this launch uses pasta's forwards.
                Err(e) if attempt < LAUNCH_PORT_ATTEMPTS && crate::nsfwd::is_join_failure(&e) => {
                    let run_dir = self.run_dir(st);
                    Self::end_netns(st, &self.cfg.root, &run_dir).await;
                    st.set_process(None);
                    tracing::warn!(sandbox = %st.name, error = %e, "port forwarder failed; launching again with pasta's forwards");
                    attempt += 1;
                }
                Err(e)
                    if st.accel == "kvm"
                        && self.cfg.accel.is_none()
                        && !kvm_required()
                        && kvm_stalled(&e) =>
                {
                    tracing::warn!(
                        sandbox = %st.name,
                        "KVM did not start a vCPU (QEMU stopped answering QMP; see `dmesg` for kvm errors), so retrying under slow TCG emulation"
                    );
                    if let Some(vm) = st.process_id.clone()
                        && !(st.netns && st.pasta_pid == Some(vm.pid))
                    {
                        vm.signal(Signal::Kill);
                        if !Self::wait_exit(&vm, Duration::from_secs(5)).await {
                            return Err(e);
                        }
                    }
                    let run_dir = self.run_dir(st);
                    Self::end_netns(st, &self.cfg.root, &run_dir).await;
                    st.set_process(None);
                    return self.launch_once(st, spec, boot, persist, true).await;
                }
                other => return other,
            }
        }
    }

    async fn launch_once(
        &self,
        st: &mut QemuState,
        spec: &StartSpec,
        boot: Boot,
        persist: bool,
        force_tcg: bool,
    ) -> Result<()> {
        let owner = boot.owner.clone();
        let bin = self.binary(st.arch).await?;
        let dir = self.run_dir(st);
        let tpm_dir = dir.join("tpm");
        let tpm_env: Option<(PathBuf, PathBuf)> = if st.tpm {
            #[cfg(not(unix))]
            return Err(VmmError::invalid("TPM requires a Unix host"));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if owner.is_none() {
                    return Err(VmmError::invalid(format!(
                        "the TPM of '{}' is only launched by a start that owns the VM",
                        st.name
                    )));
                }
                let missing = || {
                    VmmError::missing(
                        "swtpm",
                        "install it (macOS: brew install swtpm; Debian/Ubuntu: sudo apt-get install swtpm) and add it to PATH",
                    )
                };
                let bin = match host::which("swtpm") {
                    Some(b) => b,
                    None => return Err(missing()),
                };
                self.stop_tpm(st).await?;
                std::fs::create_dir_all(&tpm_dir)?;
                std::fs::set_permissions(&tpm_dir, std::fs::Permissions::from_mode(0o700))?;
                Some((bin, tpm_dir.clone()))
            }
        } else {
            None
        };
        let mut guest_ports: Vec<u16> = spec.ports.clone();
        if st.ssh.is_some() && !guest_ports.contains(&22) {
            guest_ports.push(22);
        }
        // Held until QEMU is up and owns the sockets (dropped on return).
        let mut lease = host::PortLease::default();
        let kept_ports = boot.keep_ports
            && st.qmp_port.is_some()
            && guest_ports.iter().all(|g| st.ports.contains_key(g));
        st.headless = boot.headless.unwrap_or_else(|| no_desktop(spec));
        let qmp_port = if kept_ports {
            st.qmp_port.expect("checked")
        } else {
            let mut free = lease.ports(guest_ports.len() + 1)?;
            let qmp_port = free.pop().expect("allocated");
            st.ports = guest_ports.iter().copied().zip(free).collect();
            st.qmp_port = Some(qmp_port);
            st.vnc_display = if self.cfg.vnc && !st.headless {
                lease.vnc_display(0)
            } else {
                None
            };
            qmp_port
        };
        // QMP and the display only for this process (see `qmp_socket`).
        st.qmp_socket = Some(qmp_listen(&dir, &st.name));
        st.vnc_password = st.vnc_display.map(|_| vnc_password());
        // An egress policy that blocks anything: the VM runs inside its
        // own network namespace, where the policy is enforced
        // ([`netns_script`]).
        //
        // Under the secure default ([`crate::network`]) every VM on Linux
        // runs in that namespace, policy or not: its network settings are
        // compiled there (the host's own addresses closed, pasta's resolver
        // open on 53) and the host's loopback is out of reach (`--no-map-gw`;
        // `10.0.2.2` is the namespace's own loopback). On macOS and Windows
        // the Cua network gateway enforces them instead.
        let secure = secure_netns();
        let netns_rules = if secure {
            Some(
                crate::network::vm_rules(
                    st.network.as_ref(),
                    st.egress.as_ref(),
                    st.restrict_network || spec.restrict_network,
                    &netns_context(),
                )
                .map_err(VmmError::from)?,
            )
        } else {
            // Off Linux, under Secure Spaces, the network goes through the
            // Cua network gateway, policy or not
            // ([`QemuRuntime::start_gateway`]); its rules are not the
            // namespace's.
            let gateway = gateway_mode(st);
            match st.egress.as_ref() {
                Some(p) => Some(crate::egress::check(BackendKind::Qemu, p)?)
                    .filter(|r| !gateway && r.blocks_anything()),
                None => None,
            }
        };
        st.accel = if force_tcg {
            "tcg".into()
        } else {
            self.accel_for(st.arch, &host::kvm_usable())?
        };
        refuse_windows_software_emulation(st.os, &st.accel, self.cfg.accel.is_some(), st.arch)?;
        st.cpus = spec.cpus;
        st.memory_mb = spec.memory_mb;
        st.restrict_network = spec.restrict_network
            || st
                .network
                .as_ref()
                .is_some_and(|n| n.preset == crate::network::NetworkPreset::None);
        // No point to enforce rules on this host (macOS, Windows): no
        // network at all (`restrict=on`; its published ports still answer)
        // unless the user chose No protection.
        if let Some(plan) = crate::network::gate(BackendKind::Qemu, &st.name, &qemu_settings(st))? {
            st.restrict_network = !matches!(plan, crate::network::NetworkPlan::Open { .. });
        }
        st.gateway_control = None;
        if spec.gpu.is_some() {
            st.gpu = spec.gpu.clone();
        }
        let virgl_render_node = match st.gpu.as_deref() {
            None => None,
            Some(crate::gpu::VIRGL) => {
                let host = virgl_host(&bin).await;
                let support = crate::gpu::qemu_support(std::env::consts::OS, &host);
                support.pick(crate::gpu::VIRGL).map_err(VmmError::invalid)?;
                host.render_node.map(PathBuf::from)
            }
            Some(_) => {
                return Err(VmmError::Unsupported {
                    backend: "qemu",
                    op: "a GPU other than `virgl`",
                });
            }
        };
        if !spec.extra_args.is_empty() {
            st.extra_args = spec.extra_args.clone();
        }
        st.paused = false;
        let anonymous = matches!(boot.memory, Memory::Ram);
        st.ram_file = match &boot.memory {
            Memory::File { path, .. } => Some(path.clone()),
            Memory::Ram => None,
        };
        st.free_page_reporting = boot
            .free_page_reporting
            .unwrap_or(self.cfg.free_page_reporting && anonymous && st.os == GuestOs::Linux);
        if st.free_page_reporting && !anonymous {
            return Err(VmmError::invalid(format!(
                "'{}' would restore a snapshot with free page reporting over a shared RAM \
                 file, where QEMU's discards would erase pages its other VMs read; such a \
                 snapshot must keep its RAM in its stream",
                st.name
            )));
        }

        // The bulk-lane disk: a Linux VM that boots cold gets one; a memory
        // restore keeps whatever the snapshot's device set holds.
        if !boot.incoming {
            st.bulk = st.os == GuestOs::Linux && crate::bulk::enabled();
        }
        let bulk_disk = if st.bulk {
            match crate::bulk::prepare(&dir) {
                Ok(p) => Some(p),
                Err(e) if boot.incoming => return Err(e),
                Err(e) => {
                    tracing::debug!(error = %e, "no bulk lane for this VM");
                    st.bulk = false;
                    None
                }
            }
        } else {
            None
        };

        let pidfile = dir.join("qemu.pid");
        let _ = std::fs::remove_file(&pidfile);
        self.drop_aliases(None);
        let alias = match is_pool_member(&st.name) && cfg!(unix) {
            true => {
                self.point_alias(&st.name, &dir)?;
                Some(self.run_link(&st.name))
            }
            false => None,
        };
        // The gateway first: QEMU connects to it as it starts. It ends with
        // QEMU; the guard ends it if QEMU never comes.
        let (gateway, mut gateway_guard) = if gateway_mode(st) {
            let (stream, pid) = self.start_gateway(st, &dir).await?;
            (Some(stream), GatewayGuard(process::started(pid).await?))
        } else {
            (None, GatewayGuard(None))
        };
        let mut cfg = args::LaunchConfig {
            binary: bin.clone(),
            name: st.name.clone(),
            arch: st.arch,
            os: st.os,
            accel: st.accel.clone(),
            cpus: st.cpus,
            memory_mb: st.memory_mb,
            disk: st.disk.clone(),
            disk_format: st.disk_format.clone(),
            seed_iso: st.seed_iso.clone(),
            install_iso: st.install_iso.clone(),
            tpm_socket: tpm_env.as_ref().map(|_| tpm_dir.join("swtpm.sock")),
            firmware: st.firmware.clone(),
            forwards: st.ports.iter().map(|(g, h)| (*h, *g)).collect(),
            restrict_network: st.restrict_network,
            gateway,
            vnc_display: st.vnc_display,
            qmp_port,
            qmp_listen: st.qmp_socket.clone(),
            vnc_password: st.vnc_password.is_some(),
            serial_log: Some(dir.join("serial.log")),
            pidfile: Some(pidfile.clone()),
            daemonize: false,
            loadvm: None,
            memory: boot.memory,
            incoming: boot.incoming,
            virgl_render_node,
            free_page_reporting: st.free_page_reporting,
            headless: st.headless,
            bulk: bulk_disk,
            extra: st.extra_args.clone(),
        };
        if let Some(alias) = &alias {
            cfg.address_through(&dir, alias);
        }
        let argv = args::build(&cfg);
        // Who started it: a VM nothing records is only an orphan once this
        // process is gone ([`crate::hostvms::Launcher`]).
        crate::hostvms::Launcher::here().write(&dir);
        std::fs::write(
            dir.join("cmdline"),
            format!("{} {}\n", bin.display(), argv.join(" ")),
        )?;
        tracing::info!(sandbox = %st.name, accel = %st.accel, "starting qemu");
        // A create cancelled between the launch and the moment its pid is
        // recorded would leave a running QEMU nothing knows about: the
        // guard ends whatever its pid file names unless the start finished.
        let mut launch_guard = LaunchGuard::new();
        launch_guard.owner = owner.clone();
        // Each launch has its own swtpm record, so cleanup can never reach
        // another launch's TPM through a shared pidfile.
        let record = tpm_env
            .as_ref()
            .map(|_| dir.join(format!("swtpm.{}.pid", unique_suffix())));

        // Launch detached: on Unix a throwaway `sh` backgrounds QEMU and exits,
        // so QEMU is re-parented to init (no zombie in long-lived callers) and
        // survives this process, while its stderr (crash reports, hvf/tcg
        // errors) goes to qemu.log instead of /dev/null as with -daemonize.
        let log_path = dir.join("qemu.log");
        if st.pasta_pid.is_some() || crate::pasta::read_pid(&dir).is_some() {
            Self::end_netns(st, &self.cfg.root, &dir).await;
        }
        st.netns = false;
        st.pasta_pid = None;
        #[cfg(unix)]
        let fwd = {
            // In its namespace: pasta runs the script that installs the
            // rules and then execs QEMU (so the rules are there before
            // the guest's first instruction).
            let mut relay: Option<PathBuf> = None;
            let mut tree_argv: Vec<String> = Vec::new();
            let mut fwd: Option<crate::nsfwd::Pending> = None;
            let (program, args): (PathBuf, Vec<String>) = match &netns_rules {
                Some(rules) => {
                    let pasta = host::which("pasta").ok_or_else(|| {
                        VmmError::missing(
                            "pasta",
                            "install passt (Ubuntu: sudo apt-get install passt): a QEMU VM runs \
                             in a network namespace pasta creates, which keeps it off this \
                             computer and your local network",
                        )
                    })?;
                    std::fs::write(dir.join(NETNS_SCRIPT), netns_script(rules, !secure))?;
                    // Its tree: the relay in the namespace, with a monitor
                    // of its own to publish a guest port on the
                    // namespace's loopback when a member connects; or a
                    // refusal when its tree has running members and the
                    // relay is missing (fail closed).
                    let tree_qmp = tree_qmp_listen();
                    relay = crate::tree::prepare_linux(
                        &tree_key(&st.name),
                        None,
                        &dir,
                        crate::tree::ingress_for(st.network.as_ref(), st.restrict_network),
                        args::GUEST_IP,
                        Some(&tree_qmp),
                    )?;
                    if relay.is_some() {
                        tree_argv = vec!["-qmp".into(), format!("{tree_qmp},server=on,wait=off")];
                    }
                    let mut ports: Vec<u16> = st.ports.values().copied().collect();
                    if st.qmp_socket.is_none() {
                        ports.push(qmp_port);
                    }
                    if let Some(d) = st.vnc_display {
                        ports.push(5900 + d);
                    }
                    let localhost = if secure {
                        crate::network::vm_localhost_ports(st.network.as_ref())
                            .map_err(VmmError::from)?
                    } else {
                        Vec::new()
                    };
                    // The host's ports cross into the namespace through
                    // cua's own forwarder, not pasta's splice (passt before
                    // 2025 adds ~40 ms per round trip; [`crate::nsfwd`]).
                    // Without one, pasta's forwards as before.
                    let pairs: Vec<(u16, u16)> = ports.iter().map(|p| (*p, *p)).collect();
                    fwd = crate::nsfwd::spawn(&dir, &pairs).await;
                    let pasta_ports: &[u16] = if fwd.is_some() { &[] } else { &ports };
                    let mut a = netns_pasta_args(
                        pasta_ports,
                        &localhost,
                        crate::pasta::supports_host_lo(&pasta),
                    );
                    a.push(NETNS_SCRIPT.into());
                    a.push(bin.display().to_string());
                    a.extend(argv.iter().cloned());
                    a.extend(tree_argv.iter().cloned());
                    (pasta, a)
                }
                None => (bin.clone(), argv.clone()),
            };
            // The shell runs to completion even when this future is dropped;
            // then the undo ends exactly this launch's QEMU and TPM record.
            let tpm_log = tpm_env.as_ref().map_or(String::new(), |_| {
                format!("; see {}", dir.join("swtpm.log").display())
            });
            let is_netns = netns_rules.is_some();
            let (program2, args2, log2, dir2) =
                (program.clone(), args.clone(), log_path.clone(), dir.clone());
            let relay2 = relay.clone().unwrap_or_default();
            let (record2, tpm_dir2) = (record.clone(), tpm_dir.clone());
            let (record3, tpm_dir3) = (record.clone(), tpm_dir.clone());
            let (root3, dir3, tree3) = (self.cfg.root.clone(), dir.clone(), tree_key(&st.name));
            let create = async move {
                let mut command = tokio::process::Command::new("/bin/sh");
                if is_netns {
                    crate::pasta::configure_command(&mut command);
                }
                if let (Some((swtpm, tpm_dir)), Some(record)) = (&tpm_env, &record2) {
                    command
                        .env("CUA_SWTPM", swtpm)
                        .env("CUA_TPM_DIR", tpm_dir)
                        .env("CUA_TPM_RECORD", record);
                }
                let out = command
                    .arg("-c")
                    .arg(if tpm_env.is_some() {
                        TPM_LAUNCH
                    } else {
                        QEMU_LAUNCH
                    })
                    .arg(&program2)
                    .args(&args2)
                    .env("CUA_QEMU_LOG", &log2)
                    .env("CUA_NETGW_BIN", &relay2)
                    .current_dir(&dir2)
                    .output()
                    .await;
                let failed = match out {
                    Ok(out) => match String::from_utf8_lossy(&out.stdout).trim().parse::<u32>() {
                        Ok(pid) => {
                            let vm = process::started(pid).await?;
                            return Ok::<_, VmmError>((pid, vm));
                        }
                        Err(e) => VmmError::other(format!(
                            "could not launch {}: {e}{tpm_log}",
                            program2.display()
                        )),
                    },
                    Err(e) => e.into(),
                };
                if let Some(record) = &record2 {
                    let _ = end_record(record, &tpm_dir2).await;
                }
                Err(failed)
            };
            let owner2 = owner.clone();
            let undo = move |(pid, vm): (u32, Option<ProcId>)| async move {
                let _owner = owner2;
                if is_netns {
                    let _ =
                        crate::pasta::stop_launched_qemu(pid, None, &root3, &dir3, &tree3, false)
                            .await;
                } else if let Some(vm) = vm {
                    end_launched(&vm).await;
                }
                if let Some(record) = &record3 {
                    let _ = end_record(record, &tpm_dir3).await;
                }
            };
            let (pid, vm) = crate::cleanup::complete_or_undo(create, undo).await?;
            launch_guard.process = vm.clone();
            launch_guard.tpm = record.map(|r| (r, tpm_dir.clone()));
            st.set_process(vm);
            if is_netns {
                let starttime = crate::pasta::record_pid(&dir, pid);
                st.pasta_pid = Some(pid);
                st.netns = true;
                launch_guard.pasta = Some(PastaLaunch {
                    pid,
                    root: self.cfg.root.clone(),
                    dir: dir.clone(),
                    tree_key: tree_key(&st.name),
                    starttime,
                });
            }
            fwd
        };
        #[cfg(not(unix))]
        {
            // Off Linux a policy is refused before this (egress::check).
            debug_assert!(netns_rules.is_none());
            let _ = &record; // TPM VMs are refused above off Unix.
            let log = std::fs::File::create(&log_path)?;
            let mut child = std::process::Command::new(&bin)
                .args(&argv)
                .stdout(log.try_clone()?)
                .stderr(log)
                .spawn()?;
            // `child` keeps the pid from being given out again meanwhile.
            let vm = match process::started(child.id()).await {
                Ok(vm) => vm,
                Err(e) => {
                    let _ = child.kill();
                    return Err(e);
                }
            };
            launch_guard.process = vm.clone();
            st.set_process(vm);
        }
        let finish: Result<()> = async {
            // It ended as it started.
            let Some(launched) = st.process_id.clone() else {
                return Err(qemu_exit_error(&bin, &dir, &log_path, st.netns));
            };
            let pid = launched.pid;
            let mut saw_netns_child: Option<u32> = None;
            #[cfg(unix)]
            if let Some(fwd) = fwd {
                // pasta's command (the namespace's first process) appears
                // as pasta's child at once; QEMU becomes that process.
                let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                let child = loop {
                    if let Some(c) = netns_child(pid) {
                        break Some(c);
                    }
                    if !launched.running() || tokio::time::Instant::now() >= deadline {
                        break None;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                };
                match child {
                    Some(c) => {
                        saw_netns_child = Some(c);
                        // On failure, `launch_guard.teardown` ends this launch
                        // before the next one uses the same disk.
                        fwd.join(c).await?;
                    }
                    None => {
                        drop(fwd);
                        if launched.running() && crate::pasta::children_confirmed_empty(pid) {
                            return Err(qemu_exit_error(&bin, &dir, &log_path, true));
                        }
                    }
                }
            }
            if persist {
                self.save(st)?;
            }

            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            let mut q = loop {
                if launched.liveness() == Liveness::Gone {
                    return Err(qemu_exit_error(&bin, &dir, &log_path, st.netns));
                }
                if st.netns {
                    if let Some(c) = netns_child(pid) {
                        saw_netns_child = Some(c);
                    } else if saw_netns_child.is_some()
                        && crate::pasta::children_confirmed_empty(pid)
                    {
                        // pasta's child exited while pasta stayed alive: stop it
                        // now instead of waiting out the QMP timeout.
                        return Err(qemu_exit_error(&bin, &dir, &log_path, true));
                    }
                }
                match QmpClient::connect(&qmp_addr(st)?).await {
                    Ok(q) => {
                        if st.netns {
                            // QEMU is pasta's child: that is the VM's process.
                            let child = netns_child(pid)
                                .and_then(ProcId::of)
                                // Still pasta's, so not a pid reused since.
                                .filter(|c| netns_child(pid) == Some(c.pid));
                            st.set_process(Some(child.ok_or_else(|| {
                                VmmError::other("cannot find the QEMU process under pasta")
                            })?));
                            if persist {
                                self.save(st)?;
                            }
                        }
                        break q;
                    }
                    Err(e) if tokio::time::Instant::now() >= deadline => {
                        return Err(e);
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            };
            let status = q.status().await?;
            let want = if boot.incoming {
                "inmigrate"
            } else {
                "running"
            };
            if status != want {
                return Err(VmmError::other(format!(
                    "qemu started but VM status is '{status}'"
                )));
            }
            // The display opens only with its password (QEMU refuses every
            // VNC login until one is set).
            if let Some(pw) = &st.vnc_password {
                q.execute(
                    "set_password",
                    Some(serde_json::json!({"protocol": "vnc", "password": pw})),
                )
                .await?;
            }
            Ok(())
        }
        .await;
        if let Err(e) = finish {
            launch_guard.teardown(st).await;
            return Err(e);
        }
        launch_guard.disarm();
        gateway_guard.0 = None;
        Ok(())
    }

    fn instance(&self, st: &QemuState) -> Instance {
        Instance {
            name: st.name.clone(),
            backend: BackendKind::Qemu,
            status: self.status_of(st),
            endpoints: self.endpoints_of(st),
            isolation: Isolation::Vm {
                accel: st.accel.clone(),
            },
            arch: Some(st.arch),
        }
    }

    fn endpoints_of(&self, st: &QemuState) -> Endpoints {
        let host = "127.0.0.1".to_string();
        Endpoints {
            host: host.clone(),
            ports: st.ports.clone(),
            vnc: st.vnc_display.map(|d| VncEndpoint {
                host: host.clone(),
                port: 5900 + d,
                password: st.vnc_password.clone(),
            }),
            // A unix socket or named pipe is no host port.
            qmp: st
                .qmp_port
                .filter(|_| st.qmp_socket.is_none())
                .map(|p| HostPort {
                    host: host.clone(),
                    port: p,
                }),
            serial_log: Some(self.dir(&st.name).join("serial.log")),
            bulk: st.bulk.then(|| self.dir(&st.name).join(crate::bulk::FILE)),
            ssh: match (&st.ssh, st.ports.get(&22)) {
                (Some(a), Some(p)) => Some(SshEndpoint {
                    host: host.clone(),
                    port: *p,
                    user: a.user.clone(),
                    private_key: Some(a.private_key.clone()),
                    password: a.password.clone(),
                }),
                _ => None,
            },
            container_id: None,
        }
    }

    /// Open a QMP session to a running instance.
    pub async fn qmp(&self, name: &str) -> Result<QmpClient> {
        let st = self.load(name)?;
        if !self.is_running(&st) {
            return Err(VmmError::invalid(format!(
                "sandbox '{name}' is not running"
            )));
        }
        QmpClient::connect(&qmp_addr(&st)?).await
    }

    /// Restore an internal snapshot taken by [`Runtime::checkpoint`] on a
    /// running instance (in place, RAM included).
    pub async fn restore(&self, name: &str, snapshot: &str) -> Result<()> {
        // It goes into a monitor command line.
        validate_name(snapshot)?;
        let _owner = self.own(name).await;
        refuse_tpm(
            &self.load(name)?,
            "an in-place restore (restore by forking a stopped checkpoint)",
        )?;
        let mut q = self.qmp(name).await?;
        q.loadvm(snapshot).await?;
        let mut st = self.load(name)?;
        st.paused = false;
        self.save(&st)
    }

    /// Turns an instance's writable disk into a layer of the shared store and
    /// gives the instance a fresh overlay on top of it. Returns the layer.
    ///
    /// The disk's path names a whole disk throughout: the file gets a second
    /// name in the store, and the finished overlay replaces the first one in
    /// one step. Cut short before that step, the VM keeps its disk, and a
    /// collection drops the store's name for it, which nothing leads to.
    async fn freeze(&self, st: &QemuState) -> Result<PathBuf> {
        self.freeze_with(st, async |layer, new| {
            img::create_overlay(layer, new).await.map(drop)
        })
        .await
    }

    /// [`Self::freeze`], with `overlay` making the overlay on the layer.
    async fn freeze_with(
        &self,
        st: &QemuState,
        overlay: impl AsyncFnOnce(&AdmittedDisk, &Path) -> Result<()>,
    ) -> Result<PathBuf> {
        let layers = self.layers_dir();
        std::fs::create_dir_all(&layers)?;
        let layer = layers.join(format!("{}-{}.qcow2", st.name, unique_suffix()));
        let made = async {
            if let Err(e) = std::fs::hard_link(&st.disk, &layer) {
                // A file system without hard links: a copy, which is a layer
                // once it is whole.
                tracing::debug!(sandbox = %st.name, error = %e, "copying a disk into the layer store");
                crate::disk::ensure_space(
                    &self.cfg.root,
                    std::fs::metadata(&st.disk)?.len(),
                    &format!("freeze the disk of {}", st.name),
                )?;
                replace_file(&layer, async |new| {
                    std::fs::copy(&st.disk, new)?;
                    Ok(())
                })
                .await?;
            }
            host::sync_file(&layer)?;
            host::sync_parent(&layer)?;
            let layer = self.admitted_disk(&layer)?;
            replace_file(&st.disk, async |new| overlay(&layer, new).await).await
        }
        .await;
        if let Err(e) = made {
            // The instance still has its disk; this was a second name.
            let _ = std::fs::remove_file(&layer);
            return Err(e);
        }
        Ok(layer)
    }

    /// Puts a new overlay on `backing` (of at least `size_gb` GiB) at `disk`,
    /// in one step ([`replace_file`]).
    async fn replace_disk(
        &self,
        backing: &AdmittedDisk,
        disk: &Path,
        size_gb: Option<u32>,
    ) -> Result<()> {
        replace_file(disk, async |new| {
            let overlay = img::create_overlay(backing, new).await?;
            match size_gb {
                Some(gb) => img::grow_to(&overlay, gb).await,
                None => Ok(()),
            }
        })
        .await
    }

    fn copy_vars(&self, from: &Firmware, to_dir: &Path) -> Result<Firmware> {
        Ok(match from {
            Firmware::UefiPflash {
                code,
                vars,
                vars_format,
            } => {
                std::fs::create_dir_all(to_dir)?;
                let dst = to_dir.join("efivars.qcow2");
                std::fs::copy(vars, &dst)?;
                Firmware::UefiPflash {
                    code: code.clone(),
                    vars: dst,
                    vars_format: vars_format.clone(),
                }
            }
            other => other.clone(),
        })
    }

    /// Copy the TPM state of `from` (stopped) into `to_dir/tpm`. Files are
    /// copied, never linked; anything but plain files is an error.
    fn copy_tpm(&self, from: &QemuState, to_dir: &Path) -> Result<()> {
        if !from.tpm {
            return Ok(());
        }
        // The disk of a checkpoint lives in the layer store: use the entry.
        let src = self.dir(&from.name).join("tpm");
        self.tpm_stopped(from)?;
        let dst = to_dir.join("tpm");
        std::fs::create_dir_all(&dst)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o700))?;
        }
        for entry in std::fs::read_dir(&src)? {
            let entry = entry?;
            let name = entry.file_name();
            if name == "swtpm.sock" || name == ".lock" {
                continue;
            }
            if !entry.file_type()?.is_file() {
                return Err(VmmError::other(format!(
                    "TPM state of '{}' holds {}, which is not a plain file",
                    from.name,
                    name.to_string_lossy()
                )));
            }
            std::fs::copy(entry.path(), dst.join(&name))?;
        }
        Ok(())
    }

    /// Collects unreferenced layers after a removal. The collection reads
    /// every entry's backing chain, so deleting N VMs one collection each is
    /// quadratic. Deletes that wait together share collections: a delete
    /// returns once a collection that began after its own removal has
    /// finished (its own, or one a concurrent delete ran).
    ///
    /// The removal it follows is done, so a collection that cannot run (a
    /// disk is being made in another process, or some entry cannot be read)
    /// is no error of it: every layer stays, for the next one.
    async fn collect_layers(&self) {
        use std::sync::atomic::Ordering::SeqCst;
        let ticket = self.gc_asked.fetch_add(1, SeqCst) + 1;
        let mut done = self.gc_done.lock().await;
        if *done >= ticket {
            return;
        }
        let deadline = tokio::time::Instant::now() + GC_WAIT;
        let (_g, lock) = loop {
            let g = self.lock.lock().await;
            match self.lock_goldens() {
                Ok(Some(lock)) => break (g, Ok(lock)),
                Ok(None) if tokio::time::Instant::now() < deadline => {}
                Ok(None) => {
                    break (g, Err(VmmError::other(layers::BUSY)));
                }
                Err(e) => break (g, Err(e)),
            }
            // Never waited for with the runtime lock: a start that holds the
            // golden one may need it.
            drop(g);
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        // Every removal up to `upto` happened before this collection starts.
        let upto = self.gc_asked.load(SeqCst);
        self.gc_runs.fetch_add(1, SeqCst);
        if let Err(e) = lock.and_then(|lock| self.gc_layers(&lock)) {
            tracing::warn!(error = %e, "unused QEMU disk layers were not collected");
        }
        *done = upto;
    }

    /// The bootable instances under this runtime's root: [`Runtime::list`]
    /// without the bases and checkpoints it also keeps there.
    pub fn instances(&self) -> Result<Vec<InstanceSummary>> {
        Ok(self
            .all_states()?
            .iter()
            .filter(|st| st.kind == EntryKind::Instance)
            .map(|st| InstanceSummary {
                name: st.name.clone(),
                backend: BackendKind::Qemu,
                status: self.status_of(st),
            })
            .collect())
    }

    fn all_states(&self) -> Result<Vec<QemuState>> {
        let Ok(rd) = std::fs::read_dir(&self.cfg.root) else {
            return Ok(vec![]);
        };
        let mut out = Vec::new();
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name == LAYERS
                || name == RUN_LINKS
                || name == export::IMPORTED
                || !e.path().join("state.json").exists()
            {
                continue;
            }
            if let Ok(st) = self.read_state(&name) {
                out.push(st);
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    async fn wait_exit(vm: &ProcId, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        while tokio::time::Instant::now() < deadline {
            if vm.liveness() == Liveness::Gone {
                return true;
            }
            // Short: a delete waits here, so the poll interval bounds how
            // many VMs per second can be stopped.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        vm.liveness() == Liveness::Gone
    }

    fn run_dir(&self, st: &QemuState) -> PathBuf {
        st.run_dir(&self.cfg.root)
    }

    /// End every swtpm this VM launched; a record goes only once its swtpm
    /// has exited. The first failure is returned after trying them all.
    async fn stop_tpm(&self, st: &QemuState) -> Result<()> {
        let tpm_dir = self.run_dir(st).join("tpm");
        let mut first = None;
        for record in tpm_records(&self.run_dir(st))? {
            if let Err(e) = end_record(&record, &tpm_dir).await {
                first.get_or_insert(e);
            }
        }
        first.map_or(Ok(()), Err)
    }

    /// Refuse while any swtpm of this VM is alive (or cannot be told apart
    /// from one). Signals and removes nothing.
    fn tpm_stopped(&self, st: &QemuState) -> Result<()> {
        if !st.tpm {
            return Ok(());
        }
        let run = self.run_dir(st);
        let tpm_dir = run.join("tpm");
        for record in tpm_records(&run)? {
            if let Some(pid) = record_pid(&record)?
                && swtpm_state(pid, &record, &tpm_dir) != Tpm::Gone
            {
                return Err(VmmError::invalid(format!(
                    "the TPM of '{}' is still running (swtpm {pid}); stop the VM first",
                    st.name
                )));
            }
        }
        Ok(())
    }

    async fn force_stop(&self, st: &mut QemuState, graceful: Duration) -> Result<()> {
        // A stopped VM holds no memory, whatever it was still expected to
        // grow to.
        self.release(&st.name);
        let run_dir = self.run_dir(st);
        let vm = match st.process(&self.cfg.root) {
            Found::Ours(vm) => vm,
            // Never signalled, and still recorded: it may be this VM.
            Found::Unverified(pid) => return Err(process::unverified(&st.name, pid)),
            Found::Gone => {
                st.set_process(None);
                self.drop_aliases(Some(&self.dir(&st.name)));
                Self::end_netns(st, &self.cfg.root, &run_dir).await;
                return self.stop_tpm(st).await;
            }
        };
        let pid = vm.pid;
        if st.netns && st.pasta_pid == Some(pid) {
            // QMP never connected, so `st.pid` is still `pasta`, not QEMU:
            // let `end_netns` stop any verified child before tearing `pasta` down.
            st.set_process(None);
            self.drop_aliases(Some(&self.dir(&st.name)));
            Self::end_netns(st, &self.cfg.root, &run_dir).await;
            return self.stop_tpm(st).await;
        }
        // Snapshot a legacy VM's verified parent `pasta` before QEMU exits and
        // reparents or loses its child link, when neither `st.pasta_pid` nor
        // `pasta.pid` was recorded.
        let legacy_pasta = if st.pasta_pid.is_none() && crate::pasta::read_pid(&run_dir).is_none() {
            crate::pasta::parent_qemu_pasta(pid, &self.cfg.root)
        } else {
            None
        };
        let mut exited = false;
        if !graceful.is_zero() {
            let wait = if let Ok(mut q) = self.qmp(&st.name).await {
                let _ = q.system_powerdown().await;
                graceful
            } else {
                // No monitor to ask for a shutdown: SIGTERM is QEMU's clean
                // quit, and waiting the whole grace for nothing helps no one.
                vm.signal(Signal::Term);
                Duration::from_secs(5)
            };
            exited = Self::wait_exit(&vm, wait).await;
        }
        if !exited {
            let quit = match self.qmp(&st.name).await {
                Ok(mut q) => q.quit().await.is_ok(),
                Err(_) => false,
            };
            if !quit {
                // No monitor to ask (its port is gone, or it never listened):
                // QEMU quits cleanly on SIGTERM too.
                vm.signal(Signal::Term);
            }
            exited = Self::wait_exit(&vm, Duration::from_secs(5)).await;
            if !exited {
                vm.signal(Signal::Kill);
                exited = Self::wait_exit(&vm, Duration::from_secs(5)).await;
            }
        }
        st.set_process(None);
        self.drop_aliases(Some(&self.dir(&st.name)));
        Self::end_netns(st, &self.cfg.root, &run_dir).await;
        if exited && let Some((ppid, starttime)) = legacy_pasta {
            let pidfile = run_dir.join("qemu.pid");
            if !crate::pasta::stop_process(
                ppid,
                Some(starttime),
                crate::pasta::Target::Qemu {
                    root: &self.cfg.root,
                    pidfile: &pidfile,
                },
            )
            .await
            {
                tracing::warn!(sandbox = %st.name, "pasta helper did not exit or could not be verified");
            }
        }
        self.stop_tpm(st).await
    }

    /// Writes the network gateway's rules and configuration into `dir` and
    /// starts it: the guest gets QEMU's user-network layout (10.0.2.15
    /// behind 10.0.2.2, DNS on 10.0.2.2 and 10.0.2.3), and the gateway
    /// publishes the VM's ports on the host's loopback. Returns where QEMU
    /// connects, and the gateway's pid.
    async fn start_gateway(
        &self,
        st: &mut QemuState,
        dir: &Path,
    ) -> Result<(args::NetStream, u32)> {
        let bin = crate::netgw::bin().ok_or_else(crate::netgw::missing)?;
        let (rules, domains) = gateway_rules(st)?;
        crate::netgw::write_rules_named(dir, &rules, &domains)?;
        let (stream, listen, control) = if cfg!(unix) {
            // Unix socket paths are short (104 bytes): a folder of its own
            // under the temporary directory.
            let run = gateway_run_dir(dir);
            let _ = std::fs::remove_dir_all(&run);
            std::fs::create_dir_all(&run)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o700))?;
            }
            let q = run.join("q.sock");
            let c = run.join("c.sock");
            (
                args::NetStream::Unix(q.clone()),
                format!("unix://{}", q.display()),
                format!("unix://{}", c.display()),
            )
        } else {
            let ports = host::free_ports(2)?;
            (
                args::NetStream::Tcp(ports[0]),
                format!("tcp://127.0.0.1:{}", ports[0]),
                format!("tcp://127.0.0.1:{}", ports[1]),
            )
        };
        let net = crate::netgw::Network {
            subnet: GATEWAY_SUBNET,
            gateway_ip: GATEWAY_IP,
            gateway_mac: GATEWAY_MAC,
            // QEMU's user network has the host at its gateway address.
            host_ip: Some(GATEWAY_IP),
            dhcp: true,
            static_leases: [(args::GUEST_IP.to_string(), args::GUEST_MAC.to_string())].into(),
            vfkit: None,
            qemu: Some(listen),
            dns_ips: vec![GATEWAY_DNS_IP.into()],
            forwards: st
                .ports
                .iter()
                .map(|(g, h)| (format!("127.0.0.1:{h}"), format!("{}:{g}", args::GUEST_IP)))
                .collect(),
            control: Some(control.clone()),
        };
        // Its tree: the gateway carries connections to the tree's running
        // members and takes theirs ([`crate::tree`]).
        let joined = crate::tree::join(
            &tree_key(&st.name),
            None,
            dir,
            crate::tree::ingress_for(st.network.as_ref(), st.restrict_network),
        )?;
        let mut config = crate::netgw::config(&net);
        config["tree"] = crate::tree::GatewayTree {
            sock: joined.sock,
            guest_ip: args::GUEST_IP.to_string(),
        }
        .config();
        std::fs::write(
            dir.join(crate::netgw::CONFIG_FILE),
            serde_json::to_vec_pretty(&config)?,
        )?;
        let pid = crate::netgw::start(&bin, dir, Duration::from_secs(10)).await?;
        st.gateway_control = Some(control);
        Ok((stream, pid))
    }

    /// pasta normally exits with QEMU; wait briefly for it to do so and then
    /// stop any verified survivor (TERM, then KILL) before clearing `pasta.pid`.
    pub(crate) async fn end_netns(st: &mut QemuState, root: &Path, dir: &Path) {
        #[cfg(unix)]
        crate::nsfwd::stop(dir);
        let pidfile = dir.join("qemu.pid");
        let target = crate::pasta::Target::Qemu {
            root,
            pidfile: &pidfile,
        };
        let recorded = crate::pasta::read_pid(dir);
        let mut all_gone = true;
        if let Some((pid, starttime)) = recorded
            && !crate::pasta::stop_process(pid, starttime, target).await
        {
            all_gone = false;
        }
        if let Some(p) = st.pasta_pid
            && recorded.is_none_or(|(rp, _)| rp != p)
            && !crate::pasta::stop_process(p, None, target).await
        {
            all_gone = false;
        }
        if all_gone {
            crate::pasta::clear_pid(dir);
            st.pasta_pid = None;
            st.netns = false;
        } else {
            tracing::warn!(sandbox = %st.name, "pasta helper did not exit or could not be verified");
        }
        // Its tree stops sending it connections.
        let _ = crate::tree::leave(&tree_key(&st.name));
    }
}

impl QemuRuntime {
    /// Stops the VM `name` (when it runs or is paused) and boots it again
    /// from its own disk, with `shape`'s vCPUs, memory and disk where given
    /// and its own otherwise, and the configuration it first started with.
    /// The guest's disk, ports and token are kept; its memory and running
    /// processes are not. A VM forked from a memory snapshot boots cold.
    async fn boot_from_disk(&self, name: &str, shape: &Resize) -> Result<Instance> {
        let owner = self.own(name).await;
        self.recover_disk(name).await?;
        let mut st = self.load(name)?;
        {
            let _g = self.lock.lock().await;
            // The guest is shut down, not cut off: what it wrote in its last
            // seconds (host keys, the token file) must reach the disk. A
            // paused VM runs again first so that it can.
            if st.paused
                && let Ok(mut q) = self.qmp(name).await
            {
                let _ = q.cont().await;
            }
            let graceful = self.cfg.graceful_stop.max(Duration::from_secs(30));
            self.force_stop(&mut st, graceful).await?;
            st.paused = false;
            // A memory snapshot holds the old shape's machine.
            st.restore_from = None;
            self.save(&st)?;
        }
        let dir = self.dir(name);
        let boot = Self::read_boot_config(&dir);
        let mut spec = StartSpec::new(name, ImageSource::Existing);
        spec.os = st.os;
        spec.arch = Some(st.arch);
        spec.cpus = shape.cpus.unwrap_or(st.cpus);
        spec.memory_mb = shape.memory_mb.unwrap_or(st.memory_mb);
        spec.disk_size_gb = shape.disk_gb;
        // 22 is added again for managed SSH.
        spec.ports = st
            .ports
            .keys()
            .copied()
            .filter(|p| !(*p == 22 && st.ssh.is_some()))
            .collect();
        spec.env = boot.env;
        if let Some(t) = self.guest_token(&dir) {
            spec.env
                .entry(crate::cloudinit::ENV_TOKEN_VAR.into())
                .or_insert(t);
        }
        spec.command = boot.command;
        spec.cloud_init_user_data = boot.cloud_init_user_data;
        spec.ssh = st.ssh.clone();
        spec.restrict_network = st.restrict_network;
        spec.extra_args = st.extra_args.clone();
        spec.gpu = st.gpu.clone();
        spec.probes = shape.probes.clone();
        spec.labels.insert(KEEP_SEED_LABEL.into(), "1".into());
        spec.labels.insert(KEEP_PORTS_LABEL.into(), "1".into());
        // `start` takes the VM lock again and reloads the state.
        drop(owner);
        self.start(&spec).await
    }

    /// Whether running `st` still waits for the memory it was to be restored
    /// from: whoever started it was interrupted, and nobody will send it. It
    /// can only start over. (An older cua recorded that the memory was used
    /// after its guest ran, so a guest that did run may look like this too.)
    async fn never_ran(&self, st: &QemuState) -> bool {
        if st.restore_from.is_none() || st.paused {
            return false;
        }
        match self.qmp_at(st).await {
            Ok(mut q) => q.status().await.map_or(true, |s| s != "running"),
            Err(_) => true,
        }
    }

    /// Refuses a VM that [`Self::never_ran`]: whatever lets its guest run
    /// must first record that its snapshot is used.
    async fn has_run(&self, st: &QemuState) -> Result<()> {
        match self.never_ran(st).await {
            true => Err(VmmError::invalid(format!(
                "'{}' was interrupted while it started; start it again first",
                st.name
            ))),
            false => Ok(()),
        }
    }

    /// Stops the VM `st` as a start left it, unless another task has stopped,
    /// restarted, renamed or deleted it since: the start no longer owns it.
    async fn stop_launched(&self, st: &QemuState) {
        let _owner = self.own(&st.name).await;
        let Ok(mut now) = self.load(&st.name) else {
            return;
        };
        if now.process_id.is_none() || now.process_id != st.process_id {
            return;
        }
        let stopped = match self.force_stop(&mut now, Duration::from_secs(2)).await {
            Ok(()) => self.save(&now),
            Err(e) => Err(e),
        };
        if let Err(e) = stopped {
            tracing::warn!(sandbox = %st.name, error = %e, "a VM that did not come up was not stopped");
        }
    }

    /// Readiness probes with a slirp-aware TCP check: user-mode NAT accepts
    /// host connections before the guest does, so a TCP probe connects and
    /// then asks QEMU (`info usernet`) whether *the guest side* of that
    /// connection reached ESTABLISHED.
    async fn wait_probes(&self, st: &QemuState, ep: &Endpoints, spec: &StartSpec) -> Result<()> {
        let deadline = tokio::time::Instant::now() + spec.ready_timeout;
        for probe in &spec.probes {
            loop {
                let ok = match probe {
                    Probe::Tcp { port } if st.gateway_control.is_some() => {
                        let control = st.gateway_control.as_deref().expect("checked");
                        crate::netgw::probe(control, &format!("{}:{port}", args::GUEST_IP))
                            .await
                            .unwrap_or(false)
                    }
                    Probe::Tcp { port } => self.guest_tcp_established(st, *port).await?,
                    other => crate::probe::check(ep, other).await?,
                };
                if ok {
                    break;
                }
                if !self.is_running(st) {
                    return Err(VmmError::other(format!(
                        "qemu for '{}' exited while waiting for {probe:?} (see {})",
                        st.name,
                        self.dir(&st.name).join("qemu.log").display()
                    )));
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(VmmError::Timeout {
                        name: st.name.clone(),
                        secs: spec.ready_timeout.as_secs(),
                        detail: format!("probe {probe:?} never passed"),
                    });
                }
                tokio::time::sleep(PROBE_INTERVAL).await;
            }
        }
        Ok(())
    }

    async fn guest_tcp_established(&self, st: &QemuState, guest_port: u16) -> Result<bool> {
        let host_port = *st
            .ports
            .get(&guest_port)
            .ok_or_else(|| crate::probe::not_forwarded(guest_port))?;
        let Ok(Ok(mut stream)) = tokio::time::timeout(
            Duration::from_secs(3),
            tokio::net::TcpStream::connect(("127.0.0.1", host_port)),
        )
        .await
        else {
            return Ok(false);
        };
        // While our connection is open, slirp lists the guest leg of every
        // accepted forward as `TCP[<state>] … 127.0.0.1 <host_port> … <guest_port>`;
        // it only reaches ESTABLISHED once the guest accepted.
        let mut q = QmpClient::connect(&qmp_addr(st)?).await?;
        // The guest leg is up within a round trip or two when the guest
        // listens; when it refuses, slirp closes the host side.
        let mut buf = [0u8; 1];
        for _ in 0..25 {
            let table = q.hmp("info usernet").await?;
            if usernet_established(&table, host_port, guest_port) {
                return Ok(true);
            }
            match tokio::time::timeout(
                Duration::from_millis(20),
                tokio::io::AsyncReadExt::read(&mut stream, &mut buf),
            )
            .await
            {
                // Closed or reset: the guest is not listening (yet).
                Ok(Ok(0)) | Ok(Err(_)) => return Ok(false),
                // The guest's service spoke first: it accepted.
                Ok(Ok(_)) => return Ok(true),
                Err(_) => {}
            }
        }
        Ok(false)
    }
}

/// One shared readiness budget for a start (see [`QemuRuntime::start`]).
/// Each phase receives only what is left ([`Self::spec`]), while any timeout
/// surfaced from a phase reports the whole start's budget ([`Self::report`])
/// instead of the leftover slice (which can be `0s` after an earlier phase
/// such as golden recording consumed the entire budget).
#[derive(Clone, Copy, Debug)]
struct Budget {
    deadline: tokio::time::Instant,
    total: Duration,
}

impl Budget {
    fn new(total: Duration) -> Self {
        Self {
            deadline: tokio::time::Instant::now() + total,
            total,
        }
    }

    fn left(&self) -> Duration {
        self.deadline
            .saturating_duration_since(tokio::time::Instant::now())
    }

    /// `spec` with what is left as its `ready_timeout`.
    fn spec(&self, spec: &StartSpec) -> StartSpec {
        let mut s = spec.clone();
        s.ready_timeout = self.left();
        s
    }

    /// Rewrites a phase timeout to the full start budget so the error never
    /// reports only the remaining slice (e.g. `0s`).
    fn report(&self, err: VmmError) -> VmmError {
        err.with_timeout(self.total)
    }
}

/// Guest OS and firmware for a new x86 instance. What the caller said wins;
/// what it left open comes from the disk's partition table, so any
/// containerDisk boots without per-image flags: a GPT with an ESP and no BIOS
/// boot partition needs UEFI, and Microsoft partitions mean a Windows guest.
async fn boot_hints(
    backing: Option<&AdmittedDisk>,
    arch: Arch,
    spec: &StartSpec,
) -> (GuestOs, Option<BootFirmware>) {
    let (mut os, mut want) = (spec.os, spec.firmware);
    if arch != Arch::X86_64 || (want.is_some() && os != GuestOs::Linux) {
        return (os, want);
    }
    let Some(disk) = backing else {
        return (os, want);
    };
    match img::partition_layout(disk).await {
        Ok(Some(layout)) => {
            if layout.windows && os == GuestOs::Linux {
                tracing::info!(disk = %disk.path().display(), "Windows partitions found; booting as a Windows guest");
                os = GuestOs::Windows;
            }
            if want.is_none() && layout.efi_only() {
                tracing::info!(disk = %disk.path().display(), "GPT disk without a BIOS boot partition; booting UEFI");
                want = Some(BootFirmware::Efi);
            }
        }
        Ok(None) => {}
        Err(e) => tracing::debug!(error = %e, "could not read the partition table"),
    }
    (os, want)
}

/// Whether HMP `info usernet` shows an ESTABLISHED guest connection for the
/// `host_port → guest_port` forward.
pub fn usernet_established(table: &str, host_port: u16, guest_port: u16) -> bool {
    let (h, g) = (host_port.to_string(), guest_port.to_string());
    table.lines().any(|l| {
        let cols: Vec<&str> = l.split_whitespace().collect();
        cols.first() == Some(&"TCP[ESTABLISHED]")
            && cols.get(3) == Some(&h.as_str())
            && cols.get(5) == Some(&g.as_str())
    })
}

/// The backing file qcow2 image `path` names (no `qemu-img`: read from its
/// header). `None`: it names none, or is no qcow2. An error: it cannot be
/// read, or its header makes no sense.
fn next_backing(path: &Path) -> std::io::Result<Option<PathBuf>> {
    use std::io::{Error, ErrorKind, Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    let mut h = [0u8; disk_image::V2_HEADER];
    let mut n = 0;
    while n < h.len() {
        match f.read(&mut h[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    if n < 4 || h[..4] != *b"QFI\xfb" {
        return Ok(None);
    }
    if n < h.len() {
        return Err(Error::new(
            ErrorKind::UnexpectedEof,
            "its qcow2 header is truncated",
        ));
    }
    let off = u64::from_be_bytes(h[8..16].try_into().expect("8 bytes"));
    let len = u32::from_be_bytes(h[16..20].try_into().expect("4 bytes")) as usize;
    if (off == 0) != (len == 0) {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "its qcow2 header has half a backing file reference",
        ));
    }
    if off == 0 {
        return Ok(None);
    }
    if len > 4096 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "its backing file name is too long",
        ));
    }
    let mut name = vec![0u8; len];
    f.seek(SeekFrom::Start(off))?;
    f.read_exact(&mut name)?;
    let name =
        PathBuf::from(String::from_utf8(name).map_err(|e| Error::new(ErrorKind::InvalidData, e))?);
    Ok(Some(if name.is_absolute() {
        name
    } else {
        path.parent().map(|d| d.join(&name)).unwrap_or(name)
    }))
}

/// The backing files of qcow2 image `path`, nearest first (a missing,
/// unreadable or non-qcow2 file ends the chain). As long as the longest
/// chain a VM runs on: what is cut off here looks unused.
pub fn backing_files(path: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    while out.len() < disk_image::MAX_CHAIN
        && let Ok(Some(next)) = next_backing(out.last().map_or(path, PathBuf::as_path))
    {
        out.push(next);
    }
    out
}

/// A fork source's empty overlay on its disk, copied to start each fork.
const FORK_OVERLAY: &str = "fork-overlay.qcow2";

/// Pause between readiness checks (each is a host connect plus an
/// `info usernet`, cheap enough to run often).
const PROBE_INTERVAL: Duration = Duration::from_millis(50);

/// How [`QemuRuntime::launch`] boots: where guest RAM lives, and whether
/// the VM waits for its state instead of booting.
#[derive(Clone, Debug, Default)]
pub(crate) struct Boot {
    pub memory: Memory,
    pub incoming: bool,
    /// The free-page-reporting device of the snapshot being restored
    /// (`Some`), or the runtime's choice for a boot (`None`).
    pub free_page_reporting: Option<bool>,
    /// The snapshot's display hardware (`Some(true)`: none), or the spec's
    /// (`None`: headless when its guest serves no desktop).
    pub headless: Option<bool>,
    /// Keep the host ports (forwards, QMP, VNC) of the last run: the same
    /// VM moved into a new process.
    pub keep_ports: bool,
    /// The VM's lock; kept by the launch's own cleanup; a TPM launch needs it.
    pub owner: Option<Owner>,
}

/// A held per-VM lock (see [`QemuRuntime::own`]).
pub(crate) type Owner = Arc<tokio::sync::OwnedMutexGuard<()>>;

/// The script pasta runs in a VM's namespace ([`netns_script`]).
#[cfg_attr(not(unix), allow(dead_code))]
const NETNS_SCRIPT: &str = "netns.sh";

/// The namespace's own address on pasta's link and its gateway, and where
/// pasta forwards DNS (the same as a microVM's).
#[cfg_attr(not(unix), allow(dead_code))]
const NS_IP: &str = "198.18.0.2";
#[cfg_attr(not(unix), allow(dead_code))]
const NS_GATEWAY: &str = "198.18.0.1";
const DNS_FWD: std::net::Ipv4Addr = std::net::Ipv4Addr::new(169, 254, 1, 53);
/// The resolver QEMU's user-mode network gives the guest.
const SLIRP_DNS: std::net::Ipv4Addr = std::net::Ipv4Addr::new(10, 0, 2, 3);

/// pasta's arguments for a VM's namespace: its host ports (`ports`, on
/// loopback) forwarded to the same ports in the namespace, DNS to the
/// host's resolver through [`DNS_FWD`], no way to the host's own loopback,
/// then the script. `host_lo_to_ns_lo`: this pasta takes the option that
/// keeps those forwards on the namespace's loopback, where QEMU listens
/// ([`crate::pasta`]); without it a newer pasta delivers them to the
/// namespace's public address and the connection is reset.
#[cfg_attr(not(unix), allow(dead_code))]
fn netns_pasta_args(ports: &[u16], localhost: &[u16], host_lo_to_ns_lo: bool) -> Vec<String> {
    // The `localhost` preset's ports only: the guest reaches them as
    // `10.0.2.2:<port>` (the namespace's loopback, forwarded to the host's).
    let out = crate::network::pasta_out_spec(localhost);
    let mut a: Vec<String> = [
        "--config-net",
        "-q",
        "-f",
        "-u",
        "none",
        "-T",
        out.as_str(),
        "-U",
        "none",
        "--dns-forward",
        "169.254.1.53",
        "--no-map-gw",
        "--address",
        NS_IP,
        "--netmask",
        "30",
        "--gateway",
        NS_GATEWAY,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if host_lo_to_ns_lo {
        a.push(crate::pasta::HOST_LO_TO_NS_LO.into());
    }
    // No ports: `none`, never pasta's default (`auto`, which would forward
    // every port anything in the namespace listens on).
    if ports.is_empty() {
        a.extend(["-t".into(), "none".into()]);
    }
    for p in ports {
        a.extend(["-t".into(), format!("127.0.0.1/{p}:{p}")]);
    }
    a.extend(["--".into(), "/bin/sh".into()]);
    a
}

/// The script run in a VM's namespace before QEMU: the egress rules on
/// `OUTPUT` (QEMU's user-mode network opens the guest's connections from
/// QEMU itself), a private `/etc/resolv.conf` naming pasta's DNS forward,
/// then QEMU (`$@`). `legacy`: an old policy's rules, where the forward
/// gets the verdict of the guest's resolver (`10.0.2.3`); compiled network
/// settings name the forward themselves ([`netns_context`]).
#[cfg_attr(not(unix), allow(dead_code))]
fn netns_script(rules: &crate::egress::Rules, legacy: bool) -> String {
    format!(
        "{rules}{tree}{relay}printf 'nameserver {DNS_FWD}\\n' > \"$PWD/resolv.conf\"\n\
         exec unshare -m sh -c 'mount --bind \"$0\" /etc/resolv.conf && exec \"$@\"' \"$PWD/resolv.conf\" \"$@\"\n",
        rules = netns_rules_script(rules, legacy),
        tree = crate::tree::ns_shell(crate::egress::NsHook::Output),
        relay = crate::tree::relay_start(),
    )
}

/// The rules of a running namespaced VM, refilled ([`netns_script`]'s).
fn netns_rules_script(rules: &crate::egress::Rules, legacy: bool) -> String {
    crate::egress::ns_script(
        rules,
        crate::egress::NsHook::Output,
        legacy.then_some(crate::egress::Resolver {
            guest: SLIRP_DNS,
            forward: DNS_FWD,
        }),
    )
}

/// Where a VM's QMP listens: its unix socket or named pipe, else (a VM
/// an older cua started) its loopback port.
pub(crate) fn qmp_addr(st: &QemuState) -> Result<String> {
    qmp_addr_of(st.qmp_socket.as_deref(), st.qmp_port)
}

fn qmp_addr_of(listen: Option<&str>, port: Option<u16>) -> Result<String> {
    match (listen, port) {
        (Some(a), _) => Ok(a.to_string()),
        (None, Some(port)) => Ok(format!("127.0.0.1:{port}")),
        (None, None) => Err(VmmError::other("no QMP port recorded")),
    }
}

/// Where VM `name`'s QMP listens: on Unix a socket with a random name in a
/// private (0700) directory of this user, never under the VM's own
/// directory (a warm-pool member's directory is renamed when a Space claims
/// it, and the recorded path must stay valid); on Windows a named pipe with
/// a random name.
fn qmp_listen(dir: &Path, name: &str) -> String {
    let _ = (dir, name);
    #[cfg(unix)]
    {
        format!("unix:{}", qmp_socket_path().display())
    }
    #[cfg(not(unix))]
    {
        format!("pipe:cua-qmp-{}", random_token(16))
    }
}

/// A QEMU VM's key in the tree book ([`crate::tree`]).
fn tree_key(name: &str) -> String {
    crate::tree::key("qemu", name)
}

/// The tree relay's own QMP socket on Linux (`unix:<path>`), beside the
/// VM's own monitor socket and as private ([`qmp_socket_path`]).
#[cfg_attr(not(unix), allow(dead_code))]
fn tree_qmp_listen() -> String {
    #[cfg(unix)]
    {
        format!("unix:{}", qmp_socket_path().display())
    }
    #[cfg(not(unix))]
    {
        String::new()
    }
}

/// `<tmp>/cua-qmp-<uid>/<random>.sock`. The directory is created 0700; one
/// that already exists must be ours and 0700, or the socket goes in a fresh
/// random directory instead (another user could otherwise have made it
/// first, in a shared `/tmp`).
#[cfg(unix)]
fn qmp_socket_path() -> PathBuf {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    let ours = |p: &Path| {
        std::fs::symlink_metadata(p)
            .is_ok_and(|m| m.is_dir() && m.uid() == uid && m.permissions().mode() & 0o077 == 0)
    };
    let mut private = std::env::temp_dir().join(format!("cua-qmp-{uid}"));
    if !private.exists() {
        let _ = std::fs::create_dir(&private);
        let _ = std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700));
    }
    if !ours(&private) {
        private = std::env::temp_dir().join(format!("cua-qmp-{uid}-{}", random_token(12)));
        let _ = std::fs::create_dir(&private);
        let _ = std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700));
    }
    private.join(format!("{}.sock", random_token(16)))
}

/// `n` random lowercase hex characters, from the OS's randomness on every
/// host (the standard library seeds its hasher keys from it).
fn random_token(n: usize) -> String {
    use std::hash::{BuildHasher as _, Hasher as _};
    let mut out = String::new();
    let mut i = 0u64;
    while out.len() < n {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(i);
        out.push_str(&format!("{:016x}", h.finish()));
        i += 1;
    }
    out.truncate(n);
    out
}

/// A VNC password for one run (VNC passwords are 8 characters at most).
fn vnc_password() -> String {
    random_token(8)
}

/// A VM's network settings: its own, or its old policy migrated.
fn qemu_settings(st: &QemuState) -> crate::network::NetworkSettings {
    st.network.clone().unwrap_or_else(|| {
        crate::network::NetworkSettings::migrate(
            &st.egress.clone().unwrap_or_default(),
            st.restrict_network,
        )
    })
}

/// Whether VMs run in a pasta namespace with compiled network settings:
/// on Linux, under the secure default.
fn secure_netns() -> bool {
    cfg!(target_os = "linux") && crate::network::Mode::from_env() == crate::network::Mode::Secure
}

/// What a VM's namespace knows for [`crate::network::compile`]: pasta's DNS
/// forward is the resolver (open on 53); the host's own addresses (pasta
/// would reach them) and the daemon's ports are closed. The host's loopback
/// is not mapped at all (`--no-map-gw`), and `10.0.2.2` is the namespace's
/// own loopback, where only this VM's forwards listen (QMP is a unix
/// socket).
fn netns_context() -> crate::network::NetworkContext {
    crate::network::NetworkContext {
        resolvers: vec![std::net::IpAddr::V4(DNS_FWD)],
        host_aliases: vec![],
        host_addrs: crate::network::host_addresses(),
        // The tree range: the relay in the namespace carries it to the
        // tree's running members only ([`crate::tree`]).
        tree: crate::tree::context_tree(),
        other_trees: vec![],
        daemon_ports: crate::network::daemon_ports(),
    }
}

/// The first child of process `pid` (pasta's command).
#[cfg_attr(not(unix), allow(dead_code))]
fn netns_child(pid: u32) -> Option<u32> {
    std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
        .ok()
        .and_then(|s| s.split_whitespace().next().and_then(|c| c.parse().ok()))
}

/// Whether `spec`'s guest serves no desktop (`CUA_ENV_NO_DESKTOP`), so its
/// VM needs no display or input hardware.
pub fn no_desktop(spec: &StartSpec) -> bool {
    spec.env
        .get("CUA_ENV_NO_DESKTOP")
        .map(|v| v.trim().to_ascii_lowercase())
        .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes" | "on"))
}

/// What a QEMU runtime's VMs use and may still use ([`QemuRuntime::density`]).
#[derive(Clone, Debug)]
pub struct Density {
    pub config: crate::density::DensityConfig,
    pub usage: crate::density::Usage,
    pub pending: Vec<crate::density::Pending>,
    /// VM memory (MiB) the host takes now; `None` when the OS does not say.
    pub headroom_mb: Option<u64>,
    /// The median private memory of a running VM (MiB).
    pub typical_vm_mb: Option<u64>,
}

const LAUNCH_PORT_ATTEMPTS: u32 = 4;

/// What a host that stops pasta from making its namespace gets: the secure
/// network needs it, and the guest is never started on the open network instead.
const PASTA_USERNS_HINT: &str = "This host does not let pasta create the user namespace the secure \
     network runs in (on Ubuntu 24.04 an AppArmor profile must allow `userns` for /usr/bin/pasta, \
     or set kernel.apparmor_restrict_unprivileged_userns=0).";

/// Builds the error reported when QEMU (or its `pasta` wrapper) exits during boot.
fn qemu_exit_error(bin: &Path, dir: &Path, log_path: &Path, netns: bool) -> VmmError {
    let log_text = std::fs::read_to_string(log_path).unwrap_or_default();
    let mut stderr = crate::exec::tail(&log_text, 4000);
    if netns && pasta_userns_denied(&log_text) {
        stderr = format!("{PASTA_USERNS_HINT}\n{stderr}");
    }
    VmmError::Command {
        cmd: format!("{} (see {})", bin.display(), dir.join("cmdline").display()),
        code: None,
        stderr,
    }
}

/// Whether pasta's output says it could not create its user namespace.
pub(crate) fn pasta_userns_denied(log: &str) -> bool {
    log.contains("Couldn't configure user mappings")
        || log.contains("Couldn't write to /proc/self/uid_map")
        || log.contains("Couldn't create user namespace")
}

/// Whether QEMU's stderr says a host port it was handed is already bound.
fn is_port_conflict(stderr: &str) -> bool {
    stderr.contains("Address already in use")
        || stderr.contains("Failed to find an available port")
        || stderr.contains("Could not set up host forwarding rule")
}

/// Set (`1`/`true`) by CI lanes that must run under hardware acceleration:
/// QEMU then fails instead of falling back to TCG, which boots a desktop
/// image several times slower and turns a missing /dev/kvm into a timeout.
const KVM_REQUIRED_ENV: &str = "CUA_REQUIRE_KVM";

fn kvm_required() -> bool {
    std::env::var(KVM_REQUIRED_ENV).is_ok_and(|v| matches!(v.trim(), "1" | "true" | "yes"))
}

fn kvm_stalled(e: &VmmError) -> bool {
    matches!(e, VmmError::Qmp(m) if m.contains("timed out"))
}

fn unique_suffix() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{nanos:x}")
}

/// How QEMU gets onto a Windows host. Cua installs it with winget when
/// `allow_install` is set ([`windows_install`]); this is what to do by hand.
pub const WINDOWS_QEMU_HINT: &str = "Windows VMs on a Windows PC need QEMU. Install it with \
     `winget install -e --id SoftwareFreedomConservancy.QEMU`, or from https://qemu.weilnetz.de/ \
     (then add it to PATH), or create a Linux Space instead";

/// The winget package of QEMU for Windows (the QEMU project's own build).
pub const WINDOWS_QEMU_WINGET_ID: &str = "SoftwareFreedomConservancy.QEMU";

/// Installs QEMU on a Windows host with winget (silent; Windows asks for
/// administrator approval itself). `winget` is where `which("winget")` found it.
pub(crate) async fn windows_install(
    winget: Option<PathBuf>,
    run: impl AsyncFn(&str, &[&str]) -> Result<String>,
) -> Result<()> {
    let winget = winget.ok_or_else(|| VmmError::missing("winget", WINDOWS_QEMU_HINT))?;
    tracing::info!("installing QEMU with winget");
    run(
        &winget.to_string_lossy(),
        &[
            "install",
            "-e",
            "--id",
            WINDOWS_QEMU_WINGET_ID,
            "--silent",
            "--accept-source-agreements",
            "--accept-package-agreements",
        ],
    )
    .await?;
    Ok(())
}

/// What a QEMU VM needs that `which` does not find on an `os` host, as the
/// error a create returns before pulling its image; `None` when both
/// `qemu-system-<arch>` and `qemu-img` are there.
fn missing_tools(
    arch: Arch,
    os: host::HostOs,
    which: impl Fn(&str) -> Option<PathBuf>,
) -> Option<VmmError> {
    let system = format!("qemu-system-{}", arch.qemu());
    let missing: Vec<&str> = [system.as_str(), "qemu-img"]
        .into_iter()
        .filter(|t| which(t).is_none())
        .collect();
    if missing.is_empty() {
        return None;
    }
    let hint = match os {
        host::HostOs::Windows => WINDOWS_QEMU_HINT.to_string(),
        _ => format!(
            "install QEMU (macOS: `brew install qemu`; {})",
            QemuPackageManager::linux_hint()
        ),
    };
    Some(VmmError::missing(
        format!("QEMU ({})", missing.join(", ")),
        hint,
    ))
}

pub async fn grant_kvm(
    probe: impl Fn() -> std::io::Result<()>,
    user: Option<String>,
    dry_run: bool,
    run: impl AsyncFn(&str, &[&str]) -> Result<String>,
) -> Result<Option<String>> {
    let e = match probe() {
        Ok(()) => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => e,
        Err(e) => return Ok(Some(host::kvm_hint(&e))),
    };
    let user = user.filter(|user| !user.is_empty());
    if dry_run {
        let user = user.as_deref().unwrap_or("$USER");
        return Ok(Some(format!(
            "would: add {user} to the kvm group and grant it /dev/kvm now (setfacl)"
        )));
    }
    let denied = || VmmError::PermissionDenied(host::kvm_hint(&e));
    let group = run("stat", &["-c", "%G", "/dev/kvm"]).await;
    if group.map_err(|_| denied())?.trim() != "kvm" {
        return Err(denied());
    }
    let user = match user {
        Some(user) => user,
        None => run("id", &["-un"]).await?.trim().to_string(),
    };
    run("sudo", &["-n", "usermod", "-aG", "kvm", &user])
        .await
        .map_err(|_| denied())?;
    let acl = format!("u:{user}:rw");
    let setfacl = run("sudo", &["-n", "setfacl", "-m", &acl, "/dev/kvm"]).await;
    Ok(Some(match setfacl.is_ok() && probe().is_ok() {
        true => format!("added {user} to the kvm group and granted /dev/kvm now"),
        false => {
            format!("added {user} to the kvm group; log out and back in (or run `newgrp kvm`)")
        }
    }))
}

/// Install QEMU through the host package manager (explicit opt-in).
const PACKAGE_ATTEMPTS: u32 = 3;

pub async fn install_qemu() -> Result<()> {
    install_qemu_with(
        QemuPackageManager::detect(),
        host::sudo_available,
        async |p, a| host::run(p, a).await,
    )
    .await
}

async fn install_qemu_with(
    manager: Option<(QemuPackageManager, PathBuf)>,
    sudo: impl Fn() -> bool,
    run: impl AsyncFn(&str, &[&str]) -> Result<String>,
) -> Result<()> {
    match host::HostOs::current() {
        host::HostOs::Macos => {
            let brew = host::which("brew").ok_or_else(|| {
                VmmError::missing(
                    "Homebrew",
                    "install https://brew.sh, then `brew install qemu`",
                )
            })?;
            tracing::info!("installing QEMU with Homebrew");
            run(&brew.to_string_lossy(), &["install", "qemu"]).await?;
        }
        host::HostOs::Linux => {
            let (manager, program) = manager.ok_or_else(|| {
                VmmError::missing("QEMU", "no supported package manager found (apt-get/dnf)")
            })?;
            if matches!(manager, QemuPackageManager::Apt) && !sudo() {
                let home = host::cua_home();
                tracing::info!(
                    "installing user-local QEMU at {}",
                    home.join("qemu").display()
                );
                return run(
                    "sh",
                    &[
                        "-c",
                        include_str!("install-local.sh"),
                        "cua-qemu",
                        &home.to_string_lossy(),
                    ],
                )
                .await
                .map(|_| ());
            }
            let program = program.display().to_string();
            tracing::info!("installing QEMU with {manager:?} (sudo -n)");
            for args in manager.commands(&program) {
                let refresh = args.last() == Some(&"update");
                let mut attempt = 1;
                loop {
                    match run("sudo", &args).await {
                        Ok(_) => break,
                        Err(e) if attempt < PACKAGE_ATTEMPTS => {
                            tracing::warn!(
                                "`sudo {}` failed (attempt {attempt}), retrying: {e}",
                                args.join(" ")
                            );
                            attempt += 1;
                            tokio::time::sleep(Duration::from_secs(3 * attempt as u64)).await;
                        }
                        Err(e) if refresh => {
                            tracing::warn!(
                                "package index refresh failed, installing from the current lists: {e}"
                            );
                            break;
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        host::HostOs::Windows => {
            windows_install(host::which("winget"), run).await?;
        }
    }
    Ok(())
}

#[async_trait]
impl Runtime for QemuRuntime {
    fn kind(&self) -> BackendKind {
        BackendKind::Qemu
    }

    async fn ensure_base(&self, image: &ImageSource, base_name: &str) -> Result<CheckpointInfo> {
        validate_name(base_name)?;
        let _g = self.lock.lock().await;
        if let Ok(st) = self.load(base_name) {
            if st.kind != EntryKind::Base {
                return Err(VmmError::AlreadyExists(base_name.to_string()));
            }
            return Ok(CheckpointInfo {
                name: base_name.into(),
                backend: BackendKind::Qemu,
                created_at: st.created_at,
                source: st.source,
                shared_memory: false,
            });
        }
        let arch = Arch::host();
        let src = self.resolve_source(image, arch, None).await?;
        let source = match image {
            ImageSource::Oci { reference } => Some(reference.clone()),
            ImageSource::Disk { path } => Some(path.display().to_string()),
            ImageSource::Existing => None,
        };
        let st = QemuState {
            name: base_name.into(),
            kind: EntryKind::Base,
            arch,
            os: GuestOs::Linux,
            disk: src.path().to_path_buf(),
            disk_format: src.format().as_str().into(),
            install_iso: None,
            seed_iso: None,
            firmware: Firmware::Bios,
            cpus: 2,
            memory_mb: 2048,
            ports: BTreeMap::new(),
            vnc_display: None,
            qmp_port: None,
            qmp_socket: None,
            vnc_password: None,
            pid: None,
            process_id: None,
            accel: String::new(),
            ssh: None,
            restrict_network: false,
            egress: None,
            network: None,
            netns: false,
            pasta_pid: None,
            gateway_control: None,
            extra_args: vec![],
            snapshots: vec![],
            paused: false,
            source: source.clone(),
            created_at: host::now_secs(),
            gpu: None,
            restore_from: None,
            memory: None,
            last_start: None,
            free_page_reporting: false,
            ram_file: None,
            headless: false,
            shared_memory: false,
            pinned: false,
            bulk: false,
            tpm: false,
            create_id: None,
        };
        self.save(&st)?;
        Ok(CheckpointInfo::now(base_name, BackendKind::Qemu, source))
    }

    async fn start(&self, spec: &StartSpec) -> Result<Instance> {
        // A local disk without an explicit arch boots as the architecture it
        // was built for (an amd64 disk emulated on an arm64 host), not the
        // host's.
        let detected;
        let spec = match (&spec.arch, &spec.image) {
            (None, ImageSource::Disk { path }) => {
                let path = path.clone();
                match tokio::task::spawn_blocking(move || disk_arch::detect(&path))
                    .await
                    .ok()
                    .flatten()
                {
                    Some(arch) => {
                        detected = spec.clone().arch(arch);
                        &detected
                    }
                    None => spec,
                }
            }
            _ => spec,
        };
        validate_name(&spec.name)?;
        crate::types::reject_sidecars(BackendKind::Qemu, spec)?;
        crate::types::reject_mounts(BackendKind::Qemu, spec)?;
        crate::types::reject_injection(BackendKind::Qemu, spec)?;
        // Under the secure default a host with no point for rules starts the
        // VM without network instead of refusing its lists (`launch_once`).
        if crate::network::gate(
            BackendKind::Qemu,
            &spec.name,
            &crate::network::spec_settings(spec),
        )?
        .is_none()
        {
            crate::egress::check(BackendKind::Qemu, &spec.egress)?;
        }
        crate::cloudinit::check_guest_support(spec)?;
        windows_arm_host(
            spec.os,
            spec.effective_arch(),
            Arch::host(),
            host::HostOs::current(),
        )?;
        let owner = self.own(&spec.name).await;
        self.recover_disk(&spec.name).await?;
        let (mut st, fresh_backing) = {
            let _g = self.lock.lock().await;
            match self.load(&spec.name) {
                Ok(st) => {
                    if let Some(want) = spec.labels.get(LABEL_CREATE).filter(|v| !v.is_empty())
                        && st.create_id.as_deref() != Some(want.as_str())
                    {
                        return Err(VmmError::AlreadyExists(spec.name.clone()));
                    }
                    if st.kind != EntryKind::Instance {
                        return Err(VmmError::invalid(format!(
                            "'{}' is a {:?} (a fork source); fork it into a new instance first",
                            spec.name, st.kind
                        )));
                    }
                    (st, None)
                }
                Err(VmmError::NotFound(_)) => {
                    // A cross-architecture Windows guest needs TCG by default.
                    // Refuse before resolving an OCI disk (which can download
                    // gigabytes). Keep the launch-time check for existing VMs
                    // and other cases where the chosen accelerator can change.
                    if spec.os == GuestOs::Windows
                        && spec.effective_arch() != Arch::host()
                        && matches!(&spec.image, ImageSource::Oci { .. })
                    {
                        refuse_windows_software_emulation(
                            spec.os,
                            self.cfg.accel.as_deref().unwrap_or("tcg"),
                            self.cfg.accel.is_some(),
                            spec.effective_arch(),
                        )?;
                    }
                    crate::disk::ensure_space(
                        &self.cfg.root,
                        crate::disk::GIB,
                        &format!("create VM {}", spec.name),
                    )?;
                    if self.cfg.preflight_tools {
                        self.ensure_tools(spec.effective_arch()).await?;
                    }
                    let (backing, iso) = match &spec.image {
                        ImageSource::Existing => return Err(VmmError::NotFound(spec.name.clone())),
                        ImageSource::Disk { path }
                            if path
                                .extension()
                                .is_some_and(|e| e.eq_ignore_ascii_case("iso")) =>
                        {
                            (
                                None,
                                Some(AdmittedDisk::admit_iso(path)?.path().to_path_buf()),
                            )
                        }
                        other => (
                            Some(
                                self.resolve_source(
                                    other,
                                    spec.effective_arch(),
                                    spec.bound_registry_auth().as_ref(),
                                )
                                .await?,
                            ),
                            None,
                        ),
                    };
                    let source = match &spec.image {
                        ImageSource::Oci { reference } => Some(reference.clone()),
                        ImageSource::Disk { path } => Some(path.display().to_string()),
                        ImageSource::Existing => None,
                    };
                    let st = self
                        .create_instance(&spec.name, backing.as_ref(), iso, spec, source)
                        .await?;
                    (st, backing)
                }
                Err(e) => return Err(e),
            }
        };
        // Its tree (the start spec's), recorded only after ownership is confirmed.
        crate::tree::assign(&tree_key(&spec.name), spec.tree.as_deref())?;
        // One readiness budget from here, with the image present (as the
        // SDK measures it): a golden recording, a restore with its identity
        // renewal, a cold boot after a failed restore and the probes share
        // it. Each used to get all of `ready_timeout` again, so a start
        // could take twice the budget and leave the caller's own wait for
        // cua-spacesd none of it.
        let budget = Budget::new(spec.ready_timeout);

        // The start spec's policy for a new VM (or one with none kept); a
        // kept one wins (`set_egress` changed it since).
        if st.egress.is_none() && !spec.egress.is_empty() {
            st.egress = Some(spec.egress.clone());
        }
        // Network settings: the same (a VM from before them takes the
        // spec's, else its policy is migrated at launch).
        if st.network.is_none() {
            st.network = spec.network.clone();
        }
        // A VM asked to have no network gets QEMU's `restrict=on` too.
        if spec
            .network
            .as_ref()
            .is_some_and(|n| n.preset == crate::network::NetworkPreset::None)
        {
            st.restrict_network = true;
        }
        // A new VM of a configuration with a golden snapshot restores it
        // (recording it first if needed) instead of booting.
        if let Some(backing) = fresh_backing.as_ref()
            && let Some(key) = self.golden_key(&st, spec, backing.path()).await
        {
            crate::progress::report(crate::progress::Progress::phase(
                crate::progress::Phase::Booting,
            ));
            match self
                .golden(&st, &budget.spec(spec), backing, &key)
                .await
                .map_err(|e| budget.report(e))
            {
                Ok((snap, hold)) => self.adopt_snapshot(&mut st, &snap, hold).await?,
                Err(e) => {
                    tracing::warn!(error = %e, "could not record a golden QEMU snapshot; booting cold")
                }
            }
        }

        let mut launched = false;
        let mut running = self.known_running(&st)?;
        if running && st.restore_from.is_some() {
            if self.never_ran(&st).await {
                self.force_stop(&mut st, Duration::ZERO).await?;
                self.save(&st)?;
                running = false;
            } else {
                st.restore_from = None;
                self.save_durable(&st)?;
            }
        }
        if !running {
            // Linux guests always get SSH access: the caller's, the one this
            // instance already has, or a managed per-instance key.
            let spec_owned;
            let mut spec = spec;
            if spec.ssh.is_none()
                && spec.cloud_init_user_data.is_none()
                && spec.os == GuestOs::Linux
            {
                let ssh = match st.ssh.clone() {
                    Some(s) => Some(s),
                    None => crate::cloudinit::managed_ssh(&self.dir(&st.name)).await,
                };
                if ssh.is_some() {
                    let mut s = spec.clone();
                    s.ssh = ssh;
                    spec_owned = s;
                    spec = &spec_owned;
                }
            }
            if spec.ssh.is_some() {
                st.ssh = spec.ssh.clone();
            }
            // Always seed a Linux guest (see `seed_for_spec`).
            self.write_seed(&mut st, spec).await?;
            if let Some(gb) = spec.disk_size_gb {
                img::grow_to(&self.admitted_disk(&st.disk)?, gb).await?;
            }
            crate::progress::report(crate::progress::Progress::phase(
                crate::progress::Phase::Booting,
            ));
            let dir = self.dir(&st.name);
            if let Some(snap) = st.restore_from.clone()
                && let Err(e) = self
                    .restore_memory(&mut st, &budget.spec(spec), &snap)
                    .await
                    .map_err(|e| budget.report(e))
            {
                let _ = self.force_stop(&mut st, Duration::ZERO).await;
                // No room on this host: the snapshot is fine.
                if !snap.golden || matches!(e, VmmError::HostCapacity(_)) {
                    let _ = self.save(&st);
                    return Err(e);
                }
                // A golden snapshot this host cannot load (a new QEMU, a
                // changed CPU): boot cold from the image, and drop the
                // snapshot unless other VMs' disks are layered on it. A VM
                // made earlier has its own disk on it, and keeps both.
                let Some(backing) = fresh_backing.as_ref() else {
                    let _ = self.save(&st);
                    return Err(e);
                };
                tracing::warn!(error = %e, golden = %snap.dir.display(), "golden snapshot did not restore; booting cold");
                // Saved first: its memory must never meet the new disk.
                st.restore_from = None;
                self.save_durable(&st)?;
                // This VM no longer uses it, on disk too.
                self.replace_disk(backing, &st.disk, spec.disk_size_gb)
                    .await?;
                if let Err(e) = self.drop_golden(&snap) {
                    tracing::warn!(error = %e, "the golden snapshot that did not restore stays");
                }
            }
            if st.restore_from.is_none() && !self.is_running(&st) {
                self.record_guest_token(
                    &dir,
                    spec.env
                        .get(crate::cloudinit::ENV_TOKEN_VAR)
                        .map(String::as_str),
                )?;
                Self::record_boot_config(&dir, spec)?;
                let boot = Boot {
                    memory: self.own_memory(&st, true)?,
                    incoming: false,
                    free_page_reporting: None,
                    headless: None,
                    keep_ports: spec.labels.contains_key(KEEP_PORTS_LABEL),
                    owner: Some(owner.clone()),
                };
                if let Err(e) = self.launch(&mut st, spec, boot, true).await {
                    let _ = self.force_stop(&mut st, Duration::ZERO).await;
                    let _ = self.save(&st);
                    return Err(e);
                }
                st.last_start = Some("cold".into());
                self.save(&st)?;
            }
            launched = true;
        }
        drop(owner);
        let inst = self.instance(&st);
        if !spec.probes.is_empty() {
            crate::progress::report(crate::progress::Progress::phase(
                crate::progress::Phase::WaitingForServices,
            ));
        }
        let ready = self
            .wait_probes(&st, &inst.endpoints, &budget.spec(spec))
            .await
            .map_err(|e| budget.report(e));
        // Booted (or restored) and answering, or not going to: from here on
        // the VM counts what it really uses, not what it was expected to.
        self.release(&st.name);
        if let Err(e) = ready {
            // A start that did not come up must not keep the VM it launched:
            // nothing lists it, and its memory and vCPUs would count against
            // every later create on this host until someone found it.
            if launched {
                self.stop_launched(&st).await;
            }
            return Err(e);
        }
        Ok(inst)
    }

    async fn stop(&self, name: &str) -> Result<()> {
        let _owner = self.own(name).await;
        let mut st = self.load(name)?;
        let graceful = self.cfg.graceful_stop;
        self.force_stop(&mut st, graceful).await?;
        st.paused = false;
        self.save(&st)
    }

    async fn suspend(&self, name: &str) -> Result<()> {
        let _owner = self.own(name).await;
        self.has_run(&self.load(name)?).await?;
        let mut q = self.qmp(name).await?;
        q.stop().await?;
        let mut st = self.load(name)?;
        st.paused = true;
        self.save(&st)
    }

    /// Runs a paused VM again over QMP. A VM that was stopped (its process
    /// ended; its disk is kept) boots again from its own disk, in the shape
    /// it had, as [`Self::resize`] boots it.
    async fn resume(&self, name: &str) -> Result<Instance> {
        let owner = self.own(name).await;
        let mut st = self.load(name)?;
        if st.kind == EntryKind::Instance && (!self.is_running(&st) || self.never_ran(&st).await) {
            drop(owner);
            return self.boot_from_disk(name, &Resize::default()).await;
        }
        let mut q = self.qmp(name).await?;
        if st.restore_from.take().is_some() {
            self.save_durable(&st)?;
        }
        q.cont().await?;
        st.paused = false;
        self.save(&st)?;
        Ok(self.instance(&st))
    }

    /// Gives a VM another shape: stops it (when it runs or is paused),
    /// applies the new vCPU count, memory and a larger disk, and boots it
    /// again from its own disk with the configuration it first started
    /// with. The guest's disk, ports and token are kept; its memory and
    /// running processes are not (a VM's shape is fixed while it runs).
    async fn resize(&self, name: &str, shape: &Resize) -> Result<Instance> {
        validate_name(name)?;
        {
            let _owner = self.own(name).await;
            self.recover_disk(name).await?;
        }
        let st = self.load(name)?;
        if st.kind != EntryKind::Instance {
            return Err(VmmError::invalid(format!("'{name}' is not a VM instance")));
        }
        if shape.is_empty() {
            return Err(VmmError::invalid(
                "resize needs a vCPU count, memory or disk size",
            ));
        }
        if shape.cpus == Some(0) {
            return Err(VmmError::invalid("a VM needs at least 1 vCPU"));
        }
        if shape.memory_mb.is_some_and(|m| m < 256) {
            return Err(VmmError::invalid("a VM needs at least 256 MiB of memory"));
        }
        if let Some(gb) = shape.disk_gb {
            let disk = self.admitted_disk(&st.disk)?;
            let have = img::info(&disk, true).await?.virtual_size;
            if u64::from(gb) * 1024 * 1024 * 1024 < have {
                return Err(VmmError::invalid(format!(
                    "a disk only grows: it is {} GiB, not {gb}",
                    have / (1024 * 1024 * 1024)
                )));
            }
        }
        self.boot_from_disk(name, shape).await
    }

    /// Renames running pool member `member` to `new_name` (QEMU keeps its
    /// open files across the rename, and re-opens images through the
    /// member's stable alias, [`RUN_LINKS`]) and gives its guest the Space's token
    /// and hostname. The member restored its golden snapshot as a machine
    /// of its own (its pool secret as token) when it started, and has run
    /// since: its clock and network lease are current.
    async fn claim(
        &self,
        member: &str,
        new_name: &str,
        identity: &ClaimIdentity,
    ) -> Result<Instance> {
        validate_name(new_name)?;
        let _owners = self.own_both(member, new_name).await;
        let _g = self.lock.lock().await;
        let mut st = self.load(member)?;
        if st.kind != EntryKind::Instance || !self.is_running(&st) || st.paused {
            return Err(VmmError::invalid(format!(
                "'{member}' is not a running VM, so it cannot be claimed"
            )));
        }
        if st.tpm {
            return Err(VmmError::invalid(format!(
                "'{member}' has a TPM, whose swtpm is bound to the VM's directory; it cannot be claimed"
            )));
        }
        if self.dir(new_name).exists() {
            return Err(VmmError::AlreadyExists(new_name.to_string()));
        }
        let (from, to) = (self.dir(member), self.dir(new_name));
        // A scan for golden snapshots in use must not miss the member while
        // its directory moves.
        let hold = self.hold_goldens().await?;
        crate::tree::rename(&tree_key(member), &tree_key(new_name), &to, || {
            Ok(std::fs::rename(&from, &to)?)
        })?;
        // The member's QEMU re-opens its images through the alias.
        self.point_alias(member, &to)?;
        let moved = |p: &Path| match p.strip_prefix(&from) {
            Ok(rest) => to.join(rest),
            Err(_) => p.to_path_buf(),
        };
        st.name = new_name.to_string();
        st.disk = moved(&st.disk);
        st.seed_iso = st.seed_iso.as_deref().map(moved);
        st.install_iso = st.install_iso.as_deref().map(moved);
        if let Firmware::UefiPflash { vars, .. } = &mut st.firmware {
            *vars = moved(vars);
        }
        if let Some(ssh) = &mut st.ssh {
            ssh.private_key = moved(&ssh.private_key);
        }
        st.create_id = identity
            .create_id
            .as_deref()
            .filter(|v| !v.is_empty())
            .map(str::to_string);
        self.save(&st)?;
        drop(hold);
        // The Space's token (and hostname): a seeded guest's cua-spacesd
        // follows its token file, so `Init` cannot rotate it; the identity
        // provider rewrites it. The member became a machine of its own when
        // it restored its golden snapshot.
        if let (Some(provider), Some(token)) = (&self.cfg.identity, identity.token.as_deref()) {
            let current = self
                .guest_token(&to)
                .ok_or_else(|| snapshot::no_guest_token(member))?;
            if current != token {
                provider
                    .renew(
                        &self.endpoints_of(&st),
                        &current,
                        &ClaimIdentity {
                            token: Some(token.to_string()),
                            hostname: identity.hostname.clone().or(Some(new_name.to_string())),
                            create_id: None,
                        },
                        false,
                        Duration::from_secs(30),
                    )
                    .await?;
                self.record_guest_token(&to, Some(token))?;
            }
        }
        Ok(self.instance(&st))
    }

    async fn fork(&self, source: &str, new_name: &str) -> Result<()> {
        validate_name(new_name)?;
        // `vm@snapshot` forks from an internal snapshot (disk state only).
        let (src_name, snapshot) = match source.split_once('@') {
            Some((a, b)) => (a, Some(b)),
            None => (source, None),
        };
        // It goes into a file name and a `qemu-img` option.
        snapshot.map_or(Ok(()), validate_name)?;
        let owner = self.own(src_name).await;
        self.recover_disk(src_name).await?;
        let _g = self.lock.lock().await;
        // The source's disk may be layered on a golden snapshot, and the
        // fork's will be too.
        let _hold = self.hold_goldens().await?;
        if self.state_path(new_name).exists() {
            return Err(VmmError::AlreadyExists(new_name.to_string()));
        }
        let src = self.load(src_name)?;
        if src.tpm && snapshot.is_some() {
            return refuse_tpm(&src, "a disk snapshot (fork a stopped checkpoint instead)");
        }
        if self.is_running(&src) {
            refuse_tpm(&src, "a live fork")?;
        }
        let dir = self.dir(new_name);
        // A fork that fails or is dropped before its state is saved leaves
        // nothing: a directory without a state file is listed and deleted by
        // nothing, and would keep its name taken.
        // Made by this call alone, as [`Self::create_instance`] does.
        match std::fs::create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(VmmError::AlreadyExists(new_name.to_string()));
            }
            Err(e) => return Err(e.into()),
        }
        let mut made = DirGuard(Some(dir.clone()));
        // A running VM forks with its memory: a one-time snapshot in the
        // fork's own directory, restored at the fork's first start.
        if snapshot.is_none() && self.is_running(&src) {
            if !self.restores_memory() {
                return Err(VmmError::invalid(format!(
                    "'{src_name}' is running; stop it (or checkpoint it) before forking"
                )));
            }
            let (snap, firmware, ssh) = self
                .save_memory(&src, &dir.join("snapshot"), true, &owner)
                .await?;
            let disk = dir.join("disk.qcow2");
            img::create_overlay(&self.admitted_disk(&snap.disk())?, &disk).await?;
            let st = QemuState {
                name: new_name.into(),
                kind: EntryKind::Instance,
                disk,
                disk_format: "qcow2".into(),
                firmware: self.copy_vars(&firmware, &dir)?,
                ssh: match ssh {
                    Some(s) => Some(snapshot::copy_ssh_key(&s, &dir)?),
                    None => None,
                },
                ports: BTreeMap::new(),
                vnc_display: None,
                qmp_port: None,
                qmp_socket: None,
                vnc_password: None,
                pid: None,
                process_id: None,
                snapshots: vec![],
                paused: false,
                seed_iso: None,
                source: Some(source.into()),
                created_at: host::now_secs(),
                restore_from: Some(snap),
                memory: None,
                last_start: None,
                shared_memory: false,
                pinned: false,
                create_id: None,
                ..src
            };
            self.save(&st)?;
            made.0 = None;
            return Ok(());
        }
        if self.known_running(&src)? {
            return Err(VmmError::invalid(format!(
                "'{src_name}' is running; stop it (or checkpoint it) before forking"
            )));
        }
        self.tpm_stopped(&src)?;
        let backing = match (snapshot, src.kind) {
            (Some(snap), _) => {
                // A full copy of the disk at that snapshot.
                crate::disk::ensure_space(
                    &self.cfg.root,
                    std::fs::metadata(&src.disk).map(|m| m.len()).unwrap_or(0),
                    &format!("fork {source}"),
                )?;
                let layers = self.layers_dir();
                let layer = layers.join(format!("{src_name}-{snap}-{}.qcow2", unique_suffix()));
                let disk = self.admitted_disk(&src.disk)?;
                img::convert(&disk, &layer, false, Some(snap)).await?;
                layer
            }
            (None, EntryKind::Base | EntryKind::Checkpoint) => src.disk.clone(),
            (None, EntryKind::Instance) => self.freeze(&src).await?,
        };
        let backing = self.admitted_disk(&backing)?;
        let disk = dir.join("disk.qcow2");
        match (snapshot, src.kind) {
            // Every fork of a fork source starts with the same empty overlay
            // on it: made once and copied (no `qemu-img` per fork).
            (None, EntryKind::Base | EntryKind::Checkpoint) => {
                let template = self.dir(src_name).join(FORK_OVERLAY);
                if !template.is_file() {
                    let tmp = template.with_extension(format!("tmp-{}", unique_suffix()));
                    img::create_overlay(&backing, &tmp).await?;
                    std::fs::rename(&tmp, &template)?;
                }
                std::fs::create_dir_all(&dir)?;
                std::fs::copy(&template, &disk)?;
            }
            _ => {
                img::create_overlay(&backing, &disk).await?;
            }
        }
        // A checkpoint's key may go with it; the fork keeps its own copy.
        let ssh = match &src.ssh {
            Some(s) if src.kind == EntryKind::Checkpoint && s.private_key.exists() => {
                Some(snapshot::copy_ssh_key(s, &dir)?)
            }
            other => other.clone(),
        };
        let firmware = match src.kind {
            EntryKind::Base => self.setup_firmware(&dir, src.arch, src.os, None).await?,
            _ => self.copy_vars(&src.firmware, &dir)?,
        };
        self.copy_tpm(&src, &dir)?;
        let st = QemuState {
            name: new_name.into(),
            kind: EntryKind::Instance,
            disk,
            disk_format: "qcow2".into(),
            firmware,
            ports: BTreeMap::new(),
            vnc_display: None,
            qmp_port: None,
            qmp_socket: None,
            vnc_password: None,
            pid: None,
            process_id: None,
            snapshots: vec![],
            paused: false,
            seed_iso: None,
            source: Some(source.into()),
            created_at: host::now_secs(),
            // A memory checkpoint's forks restore its memory (sharing its
            // RAM file's pages); others boot from the disk.
            restore_from: match (&src.memory, snapshot) {
                (Some(m), None) => {
                    if let Some(ram) = &m.ram_file {
                        snapshot::prefetch_ram_once(ram);
                    }
                    Some(m.clone())
                }
                _ => None,
            },
            memory: None,
            last_start: None,
            shared_memory: false,
            pinned: false,
            create_id: None,
            ssh,
            ..src
        };
        self.save(&st)?;
        made.0 = None;
        Ok(())
    }

    async fn checkpoint(&self, name: &str, checkpoint: &str) -> Result<CheckpointInfo> {
        validate_name(checkpoint)?;
        let owner = self.own(name).await;
        self.recover_disk(name).await?;
        let _g = self.lock.lock().await;
        // The disk may be layered on a golden snapshot, and the checkpoint's
        // will be too.
        let _hold = self.hold_goldens().await?;
        let mut st = self.load(name)?;
        if self.is_running(&st) {
            refuse_tpm(&st, "a live checkpoint")?;
        }
        if self.is_running(&st) && self.restores_memory() {
            // Live: a memory checkpoint entry (RAM, devices, a copy of the
            // disk layer); forks of it restore that memory with their own
            // identity. The VM keeps running.
            if self.state_path(checkpoint).exists() {
                return Err(VmmError::AlreadyExists(checkpoint.to_string()));
            }
            let dir = self.dir(checkpoint);
            let started = std::time::Instant::now();
            let seed = st.seed_iso.clone();
            let (snap, firmware, ssh) = self.save_memory(&st, &dir, false, &owner).await?;
            let mut made = DirGuard(Some(dir.clone()));
            let saved = started.elapsed();
            let mut ck = QemuState {
                name: checkpoint.into(),
                kind: EntryKind::Checkpoint,
                disk: snap.disk(),
                firmware,
                ssh,
                ports: BTreeMap::new(),
                pid: None,
                process_id: None,
                qmp_port: None,
                qmp_socket: None,
                vnc_password: None,
                vnc_display: None,
                snapshots: vec![],
                paused: false,
                seed_iso: None,
                source: Some(name.into()),
                created_at: host::now_secs(),
                restore_from: None,
                memory: Some(snap.clone()),
                last_start: None,
                shared_memory: false,
                pinned: false,
                create_id: None,
                ..st
            };
            // Forks share the checkpoint's RAM copy-on-write only when it
            // is a file; a stream that holds the RAM is loaded into one,
            // unless the VM had free page reporting (density): its restores
            // keep that balloon, and QEMU's discards over a shared RAM file
            // would erase pages other forks read, so that RAM stays in the
            // stream and each fork loads it privately.
            if needs_shared_ram(&snap) {
                match self.share_ram(&ck, &snap, seed.as_deref()).await {
                    Ok(shared) => ck.memory = Some(shared),
                    Err(e) => {
                        let _ = std::fs::remove_file(snap.disk());
                        return Err(e);
                    }
                }
            }
            self.save(&ck)?;
            made.0 = None;
            tracing::info!(
                name,
                checkpoint,
                save_ms = saved.as_millis() as u64,
                total_ms = started.elapsed().as_millis() as u64,
                cloned = snap.ram_file.is_some(),
                "QEMU memory checkpoint written"
            );
            let shared_memory = ck.memory.as_ref().is_some_and(|m| m.ram_file.is_some());
            return Ok(CheckpointInfo {
                shared_memory,
                ..CheckpointInfo::now(checkpoint, BackendKind::Qemu, Some(name.into()))
            });
        }
        if self.is_running(&st) {
            // Without an identity provider: an internal snapshot of RAM +
            // devices + disks inside the instance's qcow2. Restore with
            // `restore()`, or fork `name@ckpt` once stopped.
            let mut q = self.qmp(name).await?;
            q.savevm(checkpoint).await?;
            if !st.snapshots.iter().any(|s| s == checkpoint) {
                st.snapshots.push(checkpoint.to_string());
            }
            self.save(&st)?;
            return Ok(CheckpointInfo::now(
                checkpoint,
                BackendKind::Qemu,
                Some(name.into()),
            ));
        }
        self.known_running(&st)?;
        // Stopped: freeze the disk into an immutable checkpoint entry.
        if self.state_path(checkpoint).exists() {
            return Err(VmmError::AlreadyExists(checkpoint.to_string()));
        }
        self.tpm_stopped(&st)?;
        let layer = self.freeze(&st).await?;
        let dir = self.dir(checkpoint);
        let firmware = self.copy_vars(&st.firmware, &dir)?;
        if let Err(e) = self.copy_tpm(&st, &dir) {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
        let ck = QemuState {
            name: checkpoint.into(),
            kind: EntryKind::Checkpoint,
            disk: layer,
            firmware,
            ports: BTreeMap::new(),
            pid: None,
            process_id: None,
            qmp_port: None,
            qmp_socket: None,
            vnc_password: None,
            vnc_display: None,
            snapshots: vec![],
            paused: false,
            source: Some(name.into()),
            created_at: host::now_secs(),
            restore_from: None,
            memory: None,
            last_start: None,
            shared_memory: false,
            pinned: false,
            create_id: None,
            ..st
        };
        self.save(&ck)?;
        Ok(CheckpointInfo::now(
            checkpoint,
            BackendKind::Qemu,
            Some(name.into()),
        ))
    }

    /// Removes a stopped-checkpoint entry, or an internal snapshot given as
    /// `vm@snapshot`.
    /// In the VM's network namespace: refilled at once when it runs in
    /// one; a running VM without one (started without a policy that
    /// blocks anything) is moved into one first ([`QemuRuntime::relaunch`]:
    /// its memory carries over); a stopped VM gets it at its next start.
    async fn set_egress(
        &self,
        name: &str,
        policy: &crate::egress::EgressPolicy,
    ) -> Result<crate::egress::Enforcement> {
        let legacy_rules = crate::egress::check(BackendKind::Qemu, policy)?;
        let _owner = self.own(name).await;
        let _g = self.lock.lock().await;
        let mut st = self.load(name)?;
        if st.kind != EntryKind::Instance {
            return Err(VmmError::invalid(format!("'{name}' is not a VM instance")));
        }
        if self.is_running(&st) && !st.netns && legacy_rules.blocks_anything() {
            refuse_tpm(&st, "a move into a new network namespace")?;
        }
        let previous = st.egress.replace(policy.clone());
        let previous_network = st.network.clone();
        // The lists are its network settings' own lists too.
        st.network = Some(crate::network::NetworkSettings::with_lists(
            st.network.take(),
            policy,
        ));
        let secure = secure_netns();
        let rules = if secure {
            crate::network::vm_rules(
                st.network.as_ref(),
                None,
                st.restrict_network,
                &netns_context(),
            )
            .map_err(VmmError::from)?
        } else {
            legacy_rules
        };
        let (rules, domains) = if gateway_mode(&st) {
            gateway_rules(&st)?
        } else {
            (rules, Default::default())
        };
        if gateway_mode(&st) {
            // The gateway reloads its rules file at once (and closes the
            // connections they now refuse); a stopped VM's are written at
            // its next start.
            crate::netgw::write_rules_named(&self.dir(name), &rules, &domains)?;
        } else if self.is_running(&st) {
            let applied = if st.netns {
                let pid = st.pid.expect("running");
                crate::egress::ns_apply(pid, &netns_rules_script(&rules, !secure)).await
            } else if rules.blocks_anything() {
                self.relaunch(&mut st).await
            } else {
                Ok(())
            };
            if let Err(e) = applied {
                if self.is_running(&st) {
                    // Still in its old process: keep what it had.
                    st.egress = previous;
                    st.network = previous_network;
                }
                let _ = self.save(&st);
                return Err(e);
            }
        }
        self.save(&st)?;
        Ok(crate::egress::Enforcement::Host)
    }

    async fn egress(&self, name: &str) -> Result<crate::egress::EgressPolicy> {
        Ok(self.load(name)?.egress.unwrap_or_default())
    }

    /// Kept with the VM. In its namespace (Linux) the rules are refilled at
    /// once, except what pasta fixes at launch (the localhost ports), which
    /// changes at its next start; elsewhere at its next start.
    async fn network_events(&self, name: &str) -> Result<Vec<crate::egress::NetworkEvent>> {
        let st = self.load(name)?;
        if gateway_mode(&st) {
            // Behind the gateway, which logs every refused connection.
            return Ok(crate::netgw::read_events(&self.dir(name)));
        }
        if !st.netns || !self.is_running(&st) {
            return Ok(vec![]);
        }
        let Some(pid) = st.pid else {
            return Ok(vec![]);
        };
        let secure = secure_netns();
        let rules = if secure {
            crate::network::vm_rules(
                st.network.as_ref(),
                st.egress.as_ref(),
                st.restrict_network,
                &netns_context(),
            )
            .map_err(VmmError::from)?
        } else {
            match st.egress.as_ref() {
                Some(p) => p.parse()?,
                None => return Ok(vec![]),
            }
        };
        let labels = crate::egress::ns_drop_labels(
            &rules,
            false,
            (!secure).then_some(crate::egress::Resolver {
                guest: SLIRP_DNS,
                forward: DNS_FWD,
            }),
        );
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
        let _owner = self.own(name).await;
        let _g = self.lock.lock().await;
        let mut st = self.load(name)?;
        if st.kind != EntryKind::Instance {
            return Err(VmmError::invalid(format!("'{name}' is not a VM instance")));
        }
        let before = st.network.clone();
        st.network = Some(settings.clone());
        st.egress = Some(settings.custom.split_domains().0);
        if self.is_running(&st) {
            // Whether its tree may still connect to it.
            crate::tree::set_ingress(
                &tree_key(name),
                crate::tree::ingress_for(st.network.as_ref(), st.restrict_network),
            )?;
        }
        let ports_change = crate::network::vm_localhost_ports(before.as_ref()).ok()
            != crate::network::vm_localhost_ports(Some(settings)).ok();
        let restrict_change =
            (settings.preset == crate::network::NetworkPreset::None) != st.restrict_network;
        let applied = if self.is_running(&st) && st.netns && secure_netns() {
            let rules = crate::network::vm_rules(
                st.network.as_ref(),
                None,
                st.restrict_network,
                &netns_context(),
            )
            .map_err(VmmError::from)?;
            let pid = st.pid.expect("running");
            crate::egress::ns_apply(pid, &netns_rules_script(&rules, false)).await?;
            if ports_change || restrict_change {
                crate::network::Applied::NextStart
            } else {
                crate::network::Applied::Now
            }
        } else if gateway_mode(&st) {
            // Behind the gateway: it reloads its rules file at once (and
            // closes connections they now refuse); a stopped VM reads it
            // at its next start.
            let (rules, domains) = gateway_rules(&st)?;
            crate::netgw::write_rules_named(&self.dir(name), &rules, &domains)?;
            if self.is_running(&st) && !restrict_change {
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

    async fn delete_checkpoint(&self, checkpoint: &str) -> Result<()> {
        if let Some((vm, snap)) = checkpoint.split_once('@') {
            // It goes into a monitor command line and `qemu-img` arguments.
            validate_name(snap)?;
            let _owner = self.own(vm).await;
            self.recover_disk(vm).await?;
            let mut st = self.load(vm)?;
            if self.known_running(&st)? {
                self.qmp(vm).await?.delvm(snap).await?;
            } else {
                img::delete_snapshot(&self.admitted_disk(&st.disk)?, snap).await?;
            }
            st.snapshots.retain(|s| s != snap);
            return self.save(&st);
        }
        // Held from the look at its pin to its removal.
        let owner = self.own(checkpoint).await;
        let ck = self.load(checkpoint)?;
        match ck.kind {
            EntryKind::Checkpoint if ck.pinned => Err(VmmError::invalid(format!(
                "checkpoint '{checkpoint}' is pinned; unpin it before deleting it"
            ))),
            EntryKind::Checkpoint => self.delete_owned(checkpoint, owner, ck).await,
            k => Err(VmmError::invalid(format!(
                "'{checkpoint}' is a {k:?}, not a checkpoint"
            ))),
        }
    }

    async fn export_checkpoint(&self, checkpoint: &str) -> Result<CheckpointExport> {
        self.export(checkpoint).await
    }

    fn import_dir(&self, digest: &str) -> Option<PathBuf> {
        Some(self.imported_dir(digest))
    }

    async fn import_checkpoint(
        &self,
        checkpoint: &str,
        state: serde_json::Value,
        qcow2_rebase: Vec<(PathBuf, PathBuf)>,
    ) -> Result<()> {
        self.import(checkpoint, state, qcow2_rebase).await
    }

    fn snapshot_abis(&self) -> Vec<String> {
        self.restorable_abis()
    }

    async fn pin_checkpoint(&self, checkpoint: &str, pinned: bool) -> Result<()> {
        let _owner = self.own(checkpoint).await;
        let _g = self.lock.lock().await;
        let mut st = self.load(checkpoint)?;
        if st.kind != EntryKind::Checkpoint {
            return Err(VmmError::invalid(format!(
                "'{checkpoint}' is a {:?}, not a checkpoint",
                st.kind
            )));
        }
        st.pinned = pinned;
        self.save(&st)
    }

    async fn list(&self) -> Result<Vec<InstanceSummary>> {
        Ok(self
            .all_states()?
            .iter()
            .map(|st| InstanceSummary {
                name: st.name.clone(),
                backend: BackendKind::Qemu,
                status: self.status_of(st),
            })
            .collect())
    }

    async fn status(&self, name: &str) -> Result<Status> {
        Ok(self.status_of(&self.load(name)?))
    }

    async fn delete(&self, name: &str) -> Result<()> {
        let owner = self.own(name).await;
        let st = self.load(name)?;
        self.delete_owned(name, owner, st).await
    }

    async fn delete_if_owned(&self, name: &str, create_id: &str) -> Result<DeleteOwned> {
        if create_id.is_empty() {
            return Ok(DeleteOwned::NotOwned);
        }
        let owner = self.own(name).await;
        let st = match self.load(name) {
            Ok(st) => st,
            Err(VmmError::NotFound(_)) => return Ok(DeleteOwned::NotFound),
            Err(e) => return Err(e),
        };
        if st.create_id.as_deref() != Some(create_id) {
            return Ok(DeleteOwned::NotOwned);
        }
        match self.delete_owned(name, owner, st).await {
            Ok(()) => Ok(DeleteOwned::Deleted),
            Err(VmmError::NotFound(_)) => Ok(DeleteOwned::NotFound),
            Err(e) => Err(e),
        }
    }

    async fn endpoints(&self, name: &str) -> Result<Endpoints> {
        Ok(self.endpoints_of(&self.load(name)?))
    }

    /// Slirp-aware: whether the guest side of a forwarded connection
    /// reaches ESTABLISHED (`info usernet`); behind the network gateway,
    /// whether the gateway can open a connection to the guest's port.
    async fn guest_tcp_listening(&self, name: &str, guest_port: u16) -> Result<Option<bool>> {
        let st = self.load(name)?;
        if !self.is_running(&st) {
            return Ok(Some(false));
        }
        if let Some(control) = st.gateway_control.as_deref() {
            return crate::netgw::probe(control, &format!("{}:{guest_port}", args::GUEST_IP))
                .await
                .map(Some);
        }
        self.guest_tcp_established(&st, guest_port).await.map(Some)
    }

    async fn guest_exec(&self, name: &str) -> Result<Option<Arc<dyn GuestExec>>> {
        let ep = self.endpoints(name).await?;
        Ok(ep
            .ssh
            .as_ref()
            .map(|s| Arc::new(SshExec::from_endpoint(s)) as Arc<dyn GuestExec>))
    }
}

#[cfg(unix)]
const QEMU_LAUNCH: &str = "\"$0\" \"$@\" </dev/null >>\"$CUA_QEMU_LOG\" 2>&1 & echo $!";

#[cfg(unix)]
const TPM_LAUNCH: &str = r#""$CUA_SWTPM" socket --daemon --tpm2 --terminate --ctrl "type=unixio,path=$CUA_TPM_DIR/swtpm.sock" --pid "file=$CUA_TPM_RECORD" --tpmstate "dir=$CUA_TPM_DIR" </dev/null >>"$CUA_TPM_DIR/../swtpm.log" 2>&1 || exit 1
"$0" "$@" </dev/null >>"$CUA_QEMU_LOG" 2>&1 & echo $!"#;

#[cfg(test)]
fn test_instance_state(name: &str, dir: &Path, tpm: bool) -> QemuState {
    serde_json::from_value(serde_json::json!({
        "name": name,
        "kind": "instance",
        "arch": "aarch64",
        "os": "windows",
        "disk": dir.join("disk"),
        "disk_format": "qcow2",
        "firmware": {"type": "bios"},
        "cpus": 2,
        "memory_mb": 4096,
        "created_at": 0,
        "tpm": tpm,
    }))
    .unwrap()
}

#[cfg(all(test, unix))]
mod state_tests;
#[cfg(all(test, unix))]
mod tpm_tests;

/// The snapshot RAM file a VM shares with others, as admission counts it
/// ([`crate::density`]): a file mapped copy-on-write (`share=off`, a
/// restore or a fork) is counted once for every VM mapping it, on top of
/// each VM's private pages. A file the VM writes itself (`share=on`, a
/// golden snapshot being recorded) is that VM's own RAM, not shared with
/// anyone: it is admitted like anonymous RAM, so its memory is not counted
/// twice (once as the guest's RAM, again as the file).
fn admission_file(memory: &Memory) -> Option<PathBuf> {
    match memory {
        Memory::File {
            path,
            shared: false,
        } => Some(path.clone()),
        Memory::File { shared: true, .. } | Memory::Ram => None,
    }
}

#[cfg(test)]
mod tests {
    /// HVF cannot map the TPM window (`HV_BAD_ARGUMENT`), so a Mac gets no TPM
    /// device; other hosts keep it for Windows on ARM.
    #[test]
    fn windows_arm_has_no_tpm_on_a_mac() {
        use super::{Arch, GuestOs, host::HostOs, wants_tpm};
        assert!(!wants_tpm(GuestOs::Windows, Arch::Aarch64, HostOs::Macos));
        assert!(wants_tpm(GuestOs::Windows, Arch::Aarch64, HostOs::Linux));
        assert!(!wants_tpm(GuestOs::Linux, Arch::Aarch64, HostOs::Linux));
        assert!(!wants_tpm(GuestOs::Windows, Arch::X86_64, HostOs::Linux));
    }

    /// A VM create dropped before its state file was written takes its
    /// directory with it; one that finished keeps it.
    #[test]
    fn a_dropped_create_leaves_no_directory() {
        let d = tempfile::tempdir().unwrap();
        let dropped = d.path().join("a");
        std::fs::create_dir_all(&dropped).unwrap();
        std::fs::write(dropped.join("disk.qcow2"), b"x").unwrap();
        drop(super::DirGuard(Some(dropped.clone())));
        assert!(!dropped.exists());
        let kept = d.path().join("b");
        std::fs::create_dir_all(&kept).unwrap();
        let mut g = super::DirGuard(Some(kept.clone()));
        g.0 = None;
        drop(g);
        assert!(kept.exists());
    }

    #[test]
    fn a_windows_guest_is_never_silently_emulated() {
        use super::refuse_windows_software_emulation as refuse;
        use crate::types::{Arch, GuestOs};
        let x64 = Arch::X86_64;
        assert!(refuse(GuestOs::Windows, "tcg", false, x64).is_err());
        let e = refuse(GuestOs::Windows, "tcg", false, x64)
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("software emulation")
                && e.contains("hours")
                && e.contains(super::ALLOW_EMULATION_ENV),
            "{e}"
        );
        // Hardware acceleration, an explicit request, and other guests pass.
        assert!(refuse(GuestOs::Windows, "kvm", false, x64).is_ok());
        assert!(refuse(GuestOs::Windows, "whpx", false, x64).is_ok());
        assert!(refuse(GuestOs::Windows, "hvf", false, Arch::Aarch64).is_ok());
        assert!(refuse(GuestOs::Windows, "tcg", true, x64).is_ok());
        assert!(refuse(GuestOs::Linux, "tcg", false, x64).is_ok());
    }

    #[test]
    fn the_emulation_refusal_points_at_the_guest_that_is_fast_here() {
        use super::windows_emulation_message as msg;
        use crate::types::Arch;
        let on_mac = msg(Arch::X86_64, Arch::Aarch64);
        assert!(
            on_mac.contains("windows:11") && on_mac.contains("runs x64 apps"),
            "{on_mac}"
        );
        let on_pc = msg(Arch::Aarch64, Arch::X86_64);
        assert!(on_pc.contains("x64 Windows image"), "{on_pc}");
    }

    #[test]
    fn the_gateway_sockets_live_in_a_short_folder_of_their_own() {
        use super::gateway_run_dir;
        use std::path::Path;
        let long = Path::new("/Users/someone/.cua/vmm/qemu/a-very-long-space-name-for-a-vm");
        let a = gateway_run_dir(long);
        let b = gateway_run_dir(Path::new("/Users/someone/.cua/vmm/qemu/another"));
        assert_ne!(a, b);
        assert_eq!(a, gateway_run_dir(long), "the same VM, the same folder");
        assert!(a.starts_with(std::env::temp_dir()));
        // QEMU and the gateway need a socket path under 104 bytes.
        assert!(a.join("q.sock").as_os_str().len() < 104, "{}", a.display());
    }

    #[test]
    fn pasta_userns_denial_is_recognised() {
        assert!(pasta_userns_denied(
            "Couldn't write to /proc/self/uid_map: Operation not permitted\nCouldn't configure user mappings\nclone: Operation not permitted"
        ));
        assert!(!pasta_userns_denied("No routable interface for IPv6"));
    }

    #[test]
    fn port_conflicts_in_qemu_stderr_are_recognised() {
        assert!(is_port_conflict(
            "qemu-system-x86_64: -vnc 127.0.0.1:7: Failed to find an available port: Address already in use"
        ));
        assert!(is_port_conflict(
            "Could not set up host forwarding rule 'tcp:127.0.0.1:41000-:22'"
        ));
        assert!(!is_port_conflict(
            "qemu-system-x86_64: cannot set up guest memory"
        ));
    }

    use super::*;

    fn rt(dir: &Path) -> QemuRuntime {
        QemuRuntime::new(QemuConfig {
            root: dir.to_path_buf(),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn resize_refuses_before_stopping_anything() {
        if img::qemu_img().is_err() {
            eprintln!("qemu-img missing; skipping");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let r = rt(&tmp.path().join("qemu"));
        let image = tmp.path().join("image.qcow2");
        img::create_blank(&image, 1).await.unwrap();
        r.ensure_base(&ImageSource::disk(&image), "base")
            .await
            .unwrap();
        let mut base = r.load("base").unwrap();
        base.arch = StartSpec::new("x", ImageSource::Existing)
            .arch(Arch::X86_64)
            .effective_arch();
        r.save(&base).unwrap();
        r.fork("base", "vm1").await.unwrap();
        async fn bad(r: &QemuRuntime, s: Resize) -> String {
            r.resize("vm1", &s).await.unwrap_err().to_string()
        }
        assert!(bad(&r, Resize::default()).await.contains("needs a vCPU"));
        assert!(
            bad(
                &r,
                Resize {
                    cpus: Some(0),
                    ..Default::default()
                }
            )
            .await
            .contains("at least 1 vCPU")
        );
        assert!(
            bad(
                &r,
                Resize {
                    memory_mb: Some(64),
                    ..Default::default()
                }
            )
            .await
            .contains("256 MiB")
        );
        assert!(
            bad(
                &r,
                Resize {
                    disk_gb: Some(0),
                    ..Default::default()
                }
            )
            .await
            .contains("only grows")
        );
        assert!(matches!(
            r.resize(
                "nope",
                &Resize {
                    cpus: Some(2),
                    ..Default::default()
                }
            )
            .await,
            Err(VmmError::NotFound(_))
        ));
        // The base is not an instance.
        assert!(
            r.resize(
                "base",
                &Resize {
                    cpus: Some(2),
                    ..Default::default()
                }
            )
            .await
            .is_err()
        );
    }

    #[test]
    fn boot_config_roundtrips_privately() {
        let tmp = tempfile::tempdir().unwrap();
        let mut spec = StartSpec::new("x", ImageSource::Existing);
        spec.env.insert("A".into(), "1".into());
        spec.command = Some(vec!["sleep".into(), "9".into()]);
        QemuRuntime::record_boot_config(tmp.path(), &spec).unwrap();
        let got = QemuRuntime::read_boot_config(tmp.path());
        assert_eq!(got.env["A"], "1");
        assert_eq!(got.command.unwrap()[0], "sleep");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(tmp.path().join(BOOT_CONFIG)).unwrap();
            assert_eq!(m.permissions().mode() & 0o077, 0);
        }
        assert!(
            QemuRuntime::read_boot_config(&tmp.path().join("none"))
                .env
                .is_empty()
        );
    }

    /// Deleting many VMs together runs far fewer layer collections than
    /// deletes, and every delete returns only after a collection that began
    /// after its own removal (so its layers are gone when it returns).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_layer_collections_are_shared() {
        use std::sync::atomic::Ordering::SeqCst;
        let tmp = tempfile::tempdir().unwrap();
        let r = std::sync::Arc::new(rt(&tmp.path().join("qemu")));
        std::fs::create_dir_all(r.layers_dir()).unwrap();
        let n = 64usize;
        // Hold the runtime lock so every "delete" is waiting for a
        // collection when it opens.
        let held = r.lock.lock().await;
        let mut tasks = Vec::new();
        for i in 0..n {
            let r = r.clone();
            // Each delete leaves one unreferenced layer, then collects.
            let layer = r.layers_dir().join(format!("l{i}.qcow2"));
            std::fs::write(&layer, b"x").unwrap();
            tasks.push(tokio::spawn(async move {
                r.collect_layers().await;
                assert!(
                    !layer.exists(),
                    "layer {i} still there after its delete returned"
                );
            }));
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(held);
        for t in tasks {
            t.await.unwrap();
        }
        let runs = r.gc_runs.load(SeqCst);
        assert!(
            (1..=3).contains(&runs),
            "{runs} collections for {n} deletes"
        );
    }

    /// Exercises create → fork → checkpoint → gc against real qemu-img
    /// without booting anything.
    #[tokio::test]
    async fn pinned_checkpoints_and_fork_overlays_without_booting() {
        if img::qemu_img().is_err() {
            eprintln!("qemu-img missing; skipping");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("qemu");
        let r = rt(&root);
        let image = tmp.path().join("image.qcow2");
        img::create_blank(&image, 1).await.unwrap();
        r.ensure_base(&ImageSource::disk(&image), "base")
            .await
            .unwrap();
        let mut base = r.load("base").unwrap();
        base.arch = Arch::X86_64;
        r.save(&base).unwrap();
        r.fork("base", "vm1").await.unwrap();
        r.checkpoint("vm1", "ck1").await.unwrap();

        // Forks of a fork source copy one empty overlay made on first use.
        r.fork("ck1", "f1").await.unwrap();
        let template = root.join("ck1").join(FORK_OVERLAY);
        assert!(template.is_file());
        r.fork("ck1", "f2").await.unwrap();
        let ck = r.load("ck1").unwrap();
        for f in ["f1", "f2"] {
            let st = r.load(f).unwrap();
            assert!(!st.pinned && !st.shared_memory, "{f} inherits no pin");
            let chain = img::chain_files(&st.disk).await.unwrap();
            assert_eq!(
                std::fs::canonicalize(&chain[1]).unwrap(),
                std::fs::canonicalize(&ck.disk).unwrap(),
                "{f} sits on the checkpoint's layer"
            );
        }
        assert_ne!(r.load("f1").unwrap().disk, r.load("f2").unwrap().disk);

        // Pinning: only checkpoints; a pinned one is not deleted.
        assert!(r.pin_checkpoint("vm1", true).await.is_err());
        r.pin_checkpoint("ck1", true).await.unwrap();
        assert!(r.load("ck1").unwrap().pinned);
        let err = r.delete_checkpoint("ck1").await.unwrap_err();
        assert!(err.to_string().contains("pinned"), "{err}");
        assert!(r.load("ck1").is_ok());
        r.pin_checkpoint("ck1", false).await.unwrap();

        // A fork that has not restored the checkpoint's memory yet holds it.
        let mut f1 = r.load("f1").unwrap();
        f1.restore_from = Some(MemorySnapshot {
            dir: root.join("ck1"),
            ram_file: Some(root.join("ck1").join("mem.ram")),
            golden: false,
            one_shot: false,
            state_file: None,
            disk: Some(ck.disk.clone()),
            free_page_reporting: false,
            headless: false,
            bulk: false,
        });
        r.save(&f1).unwrap();
        let err = r.delete_checkpoint("ck1").await.unwrap_err();
        assert!(err.to_string().contains("'f1'"), "{err}");
        r.delete("f1").await.unwrap();

        // Unpinned and unused: deleted; f2 keeps the layer it sits on.
        r.delete_checkpoint("ck1").await.unwrap();
        assert!(r.load("ck1").is_err());
        let d = r.load("f2").unwrap().disk;
        assert!(img::chain_files(&d).await.is_ok(), "f2 chain broken");
        for vm in ["f2", "vm1", "base"] {
            r.delete(vm).await.unwrap();
        }
        let left = std::fs::read_dir(root.join(LAYERS))
            .map(|d| d.count())
            .unwrap_or(0);
        assert_eq!(left, 0, "unreferenced layers should be garbage-collected");
    }

    #[test]
    fn windows_arm_host_policy() {
        use host::HostOs::*;
        let x86 = "Windows on ARM guests need an arm64 host (Apple silicon, or arm64 Linux with KVM); this host is x86_64";
        let win = "Windows on ARM guests need swtpm for their TPM, which runs on macOS and Linux hosts only";
        let msg = |r: Result<()>| match r.unwrap_err() {
            VmmError::Invalid(m) => m,
            e => panic!("{e:?}"),
        };
        let (w, a) = (GuestOs::Windows, Arch::Aarch64);
        assert_eq!(msg(windows_arm_host(w, a, Arch::X86_64, Linux)), x86);
        assert_eq!(msg(windows_arm_host(w, a, Arch::Aarch64, Windows)), win);
        assert!(windows_arm_host(w, a, Arch::Aarch64, Macos).is_ok());
        assert!(windows_arm_host(w, a, Arch::Aarch64, Linux).is_ok());
        assert!(windows_arm_host(GuestOs::Linux, a, Arch::X86_64, Linux).is_ok());
        assert!(windows_arm_host(w, Arch::X86_64, Arch::X86_64, Linux).is_ok());
    }

    #[test]
    fn windows_arm_memory_floor() {
        let (w, a) = (GuestOs::Windows, Arch::Aarch64);
        assert_eq!(guest_memory_mb(w, a, 2048), 4096);
        assert_eq!(guest_memory_mb(w, a, 4096), 4096);
        assert_eq!(guest_memory_mb(w, a, 8192), 8192);
        assert_eq!(guest_memory_mb(GuestOs::Linux, a, 2048), 2048);
        assert_eq!(guest_memory_mb(w, Arch::X86_64, 2048), 2048);
    }

    #[cfg(unix)]
    fn invalid(r: Result<impl std::fmt::Debug>) -> String {
        match r.unwrap_err() {
            VmmError::Invalid(m) => m,
            e => panic!("{e:?}"),
        }
    }

    #[cfg(unix)]
    /// A runtime with a base, a stopped TPM VM `vm1`, and its TPM files.
    async fn tpm_runtime(tmp: &Path) -> Option<QemuRuntime> {
        if img::qemu_img().is_err() {
            eprintln!("qemu-img missing; skipping");
            return None;
        }
        let root = tmp.join("qemu");
        let r = rt(&root);
        let image = tmp.join("image.qcow2");
        img::create_blank(&image, 1).await.unwrap();
        r.ensure_base(&ImageSource::disk(&image), "base")
            .await
            .unwrap();
        let mut base = r.load("base").unwrap();
        base.arch = Arch::X86_64;
        r.save(&base).unwrap();
        r.fork("base", "vm1").await.unwrap();
        let mut vm = r.load("vm1").unwrap();
        vm.tpm = true;
        r.save(&vm).unwrap();
        let tpm = root.join("vm1/tpm");
        std::fs::create_dir_all(&tpm).unwrap();
        std::fs::write(tpm.join("tpm2-00.permall"), b"keys-1").unwrap();
        Some(r)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tpm_state_follows_stopped_fork_and_checkpoint() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let tmp = tempfile::tempdir().unwrap();
        let Some(r) = tpm_runtime(tmp.path()).await else {
            return;
        };
        let root = tmp.path().join("qemu");
        let _sock =
            std::os::unix::net::UnixListener::bind(root.join("vm1/tpm/swtpm.sock")).unwrap();
        r.checkpoint("vm1", "ck1").await.unwrap();
        let (src, ck) = (
            root.join("vm1/tpm/tpm2-00.permall"),
            root.join("ck1/tpm/tpm2-00.permall"),
        );
        assert_eq!(std::fs::read(&ck).unwrap(), b"keys-1");
        assert!(!root.join("ck1/tpm/swtpm.sock").exists());
        assert!(r.load("ck1").unwrap().tpm);
        assert_ne!(
            std::fs::metadata(&src).unwrap().ino(),
            std::fs::metadata(&ck).unwrap().ino()
        );
        std::fs::write(&src, b"keys-2").unwrap();
        assert_eq!(std::fs::read(&ck).unwrap(), b"keys-1");
        r.fork("ck1", "f1").await.unwrap();
        assert_eq!(
            std::fs::read(root.join("f1/tpm/tpm2-00.permall")).unwrap(),
            b"keys-1"
        );
        assert!(r.load("f1").unwrap().tpm);
        for d in ["ck1", "f1"] {
            let m = std::fs::metadata(root.join(d).join("tpm")).unwrap();
            assert_eq!(m.permissions().mode() & 0o777, 0o700, "{d}");
        }
        // A stopped fork of the VM itself carries the current state.
        r.fork("vm1", "f2").await.unwrap();
        assert_eq!(
            std::fs::read(root.join("f2/tpm/tpm2-00.permall")).unwrap(),
            b"keys-2"
        );

        let msg = "holds TPM state, which is not copied between hosts";
        let err = invalid(r.export("ck1").await);
        assert_eq!(err, format!("checkpoint 'ck1' {msg}"));
        let mut state = serde_json::to_value(r.load("ck1").unwrap()).unwrap();
        state["tpm"] = true.into();
        let err = invalid(r.import("ck2", state, vec![]).await);
        assert_eq!(err, format!("checkpoint 'ck2' {msg}"));
    }

    /// A stopped checkpoint's disk lives in the shared layer store; deleting
    /// it must not treat that store as its run directory.
    #[cfg(unix)]
    #[tokio::test]
    async fn deleting_a_checkpoint_leaves_a_swtpm_in_the_layer_store_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let Some(r) = tpm_runtime(tmp.path()).await else {
            return;
        };
        r.checkpoint("vm1", "ck1").await.unwrap();
        let shared = r.load("ck1").unwrap().disk.parent().unwrap().to_path_buf();
        assert_ne!(shared, r.dir("ck1"), "the checkpoint's disk is shared");
        let link = super::tpm_tests::fake_swtpm_link(tmp.path());
        let mut other = super::tpm_tests::spawn_fake(
            &link,
            &shared.join("swtpm.other.pid"),
            &shared.join("tpm"),
        );
        r.delete("ck1").await.unwrap();
        assert!(r.load("ck1").is_err());
        assert!(
            other.try_wait().unwrap().is_none(),
            "a swtpm that is not the checkpoint's was stopped"
        );
        other.kill().unwrap();
        other.wait().unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tpm_copy_fails_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let Some(r) = tpm_runtime(tmp.path()).await else {
            return;
        };
        let root = tmp.path().join("qemu");
        std::fs::create_dir(root.join("vm1/tpm/nested")).unwrap();
        assert!(r.checkpoint("vm1", "ck1").await.is_err());
        assert!(!root.join("ck1").exists());
        std::fs::remove_dir_all(root.join("vm1/tpm")).unwrap();
        assert!(r.checkpoint("vm1", "ck2").await.is_err());
        assert!(!root.join("ck2").exists());
        assert!(r.load("ck1").is_err() && r.load("ck2").is_err());
        assert!(r.load("vm1").is_ok());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fork_and_checkpoint_refuse_a_live_tpm_before_freezing() {
        let tmp = tempfile::tempdir().unwrap();
        let Some(r) = tpm_runtime(tmp.path()).await else {
            return;
        };
        let root = tmp.path().join("qemu");
        let link = super::tpm_tests::fake_swtpm_link(tmp.path());
        let mut fake = super::tpm_tests::spawn_fake(
            &link,
            &root.join("vm1/swtpm.a.pid"),
            &root.join("vm1/tpm"),
        );
        let disk = r.load("vm1").unwrap().disk;
        let count = |r: &QemuRuntime| std::fs::read_dir(r.layers_dir()).map_or(0, |d| d.count());
        let layers = count(&r);
        let e = r.checkpoint("vm1", "ck1").await.unwrap_err().to_string();
        assert!(e.contains("still running"), "{e}");
        let e = r.fork("vm1", "vm2").await.unwrap_err().to_string();
        assert!(e.contains("still running"), "{e}");
        assert_eq!(r.load("vm1").unwrap().disk, disk);
        assert_eq!(count(&r), layers);
        assert!(r.load("ck1").is_err() && r.load("vm2").is_err());
        fake.kill().unwrap();
        fake.wait().unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_copy_waiting_for_its_vm_lets_unrelated_vms_proceed() {
        let tmp = tempfile::tempdir().unwrap();
        let Some(r) = tpm_runtime(tmp.path()).await else {
            return;
        };
        let r = Arc::new(r);
        let root = tmp.path().join("qemu");
        // Each copy of vm1 waits behind its owner while a fork of another
        // source completes; the copy finishes once vm1 is released.
        for (other, checkpoint) in [("other1", false), ("other2", true)] {
            let owner = r.own("vm1").await;
            let r2 = r.clone();
            let copy = tokio::spawn(async move {
                match checkpoint {
                    true => r2.checkpoint("vm1", "ck1").await.map(drop),
                    false => r2.fork("vm1", "f1").await,
                }
            });
            // The single-threaded test runtime runs the copy until it waits.
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            tokio::time::timeout(Duration::from_secs(10), r.fork("base", other))
                .await
                .expect("an unrelated fork completes while a copy waits")
                .unwrap();
            assert!(!copy.is_finished(), "the copy waits for vm1");
            drop(owner);
            copy.await.unwrap().unwrap();
        }
        assert!(root.join("f1/tpm/tpm2-00.permall").exists());
        assert!(root.join("ck1/tpm/tpm2-00.permall").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn live_tpm_vm_refusals() {
        let tmp = tempfile::tempdir().unwrap();
        let Some(r) = tpm_runtime(tmp.path()).await else {
            return;
        };
        let root = tmp.path().join("qemu");
        let names = |r: &QemuRuntime| {
            let mut v: Vec<_> = std::fs::read_dir(&r.cfg.root)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            v.sort();
            v
        };
        let before = names(&r);
        let refused = |what: &str| {
            format!("'vm1' has a TPM, whose state cannot follow {what}; stop it first")
        };
        // A stopped TPM VM refuses a disk-snapshot fork.
        assert_eq!(
            invalid(r.fork("vm1@snap", "x").await),
            refused("a disk snapshot (fork a stopped checkpoint instead)")
        );
        let mut vm = r.load("vm1").unwrap();
        vm.set_process(ProcId::of(std::process::id()));
        r.save(&vm).unwrap();
        assert_eq!(invalid(r.fork("vm1", "x").await), refused("a live fork"));
        assert_eq!(
            invalid(r.checkpoint("vm1", "x").await),
            refused("a live checkpoint")
        );
        assert_eq!(
            invalid(r.restore("vm1", "s").await),
            refused("an in-place restore (restore by forking a stopped checkpoint)")
        );
        let block = crate::egress::EgressPolicy {
            deny: vec!["all".into()],
            ..Default::default()
        };
        assert_eq!(
            invalid(r.set_egress("vm1", &block).await),
            refused("a move into a new network namespace")
        );
        // A policy that blocks nothing needs no namespace, so it is saved.
        r.set_egress("vm1", &Default::default()).await.unwrap();
        assert_eq!(names(&r), before);
        assert!(!root.join("x").exists());
    }

    #[tokio::test]
    async fn disk_chain_bookkeeping_without_booting() {
        if img::qemu_img().is_err() {
            eprintln!("qemu-img missing; skipping");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("qemu");
        let r = rt(&root);
        let image = tmp.path().join("image.qcow2");
        img::create_blank(&image, 1).await.unwrap();

        // Base → fork → instance chain.
        r.ensure_base(&ImageSource::disk(&image), "base")
            .await
            .unwrap();
        r.ensure_base(&ImageSource::disk(&image), "base")
            .await
            .unwrap(); // idempotent
        let arch_spec = StartSpec::new("x", ImageSource::Existing).arch(Arch::X86_64);
        // x86 + linux → BIOS, so no firmware lookup is needed.
        let mut base = r.load("base").unwrap();
        base.arch = arch_spec.effective_arch();
        r.save(&base).unwrap();
        r.fork("base", "vm1").await.unwrap();
        assert!(matches!(
            r.fork("base", "vm1").await,
            Err(VmmError::AlreadyExists(_))
        ));
        let vm1 = r.load("vm1").unwrap();
        assert_eq!(vm1.kind, EntryKind::Instance);
        let chain = img::chain_files(&vm1.disk).await.unwrap();
        assert_eq!(chain.len(), 2);

        // Stopped checkpoint freezes vm1's disk into a layer shared by both.
        r.checkpoint("vm1", "ck1").await.unwrap();
        let vm1 = r.load("vm1").unwrap();
        let ck = r.load("ck1").unwrap();
        assert_eq!(ck.kind, EntryKind::Checkpoint);
        let chain = img::chain_files(&vm1.disk).await.unwrap();
        assert_eq!(chain.len(), 3);
        assert_eq!(
            std::fs::canonicalize(&chain[1]).unwrap(),
            std::fs::canonicalize(&ck.disk).unwrap()
        );

        // Fork from the checkpoint and from a stopped instance.
        r.fork("ck1", "vm2").await.unwrap();
        r.fork("vm1", "vm3").await.unwrap();
        let names: Vec<_> = r
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, ["base", "ck1", "vm1", "vm2", "vm3"]);
        assert!(
            r.list()
                .await
                .unwrap()
                .iter()
                .all(|s| s.status == Status::Stopped)
        );

        // Checkpoints/bases refuse to boot.
        let err = r
            .start(&StartSpec::new("ck1", ImageSource::Existing))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("fork source"));

        // Deleting the checkpoint keeps layers still used by vm1/vm2.
        r.delete("ck1").await.unwrap();
        for vm in ["vm1", "vm2", "vm3"] {
            let d = r.load(vm).unwrap().disk;
            assert!(img::chain_files(&d).await.is_ok(), "{vm} chain broken");
        }
        for vm in ["vm1", "vm2", "vm3", "base"] {
            r.delete(vm).await.unwrap();
        }
        let left = std::fs::read_dir(root.join(LAYERS))
            .map(|d| d.count())
            .unwrap_or(0);
        assert_eq!(left, 0, "unreferenced layers should be garbage-collected");
        assert!(image.exists(), "the source image is never deleted");
    }

    #[test]
    fn the_secure_default_namespace_closes_the_host_and_opens_dns() {
        crate::tree::force_enabled_in_this_test();
        let mut ctx = netns_context();
        ctx.host_addrs = vec!["10.0.1.5".parse().unwrap()];
        ctx.daemon_ports = vec![4100];
        let rules = crate::network::compile_mode(
            &crate::network::NetworkSettings::internet(),
            &ctx,
            crate::network::Mode::Secure,
        )
        .unwrap();
        let s = netns_script(&rules, false);
        // The tree: QEMU's TCP to the range goes to the relay; anything
        // else to it stops first in OUTPUT; the relay starts before QEMU.
        assert!(
            s.contains(
                "iptables -t nat -A OUTPUT -d 198.19.0.0/16 -p tcp -j REDIRECT --to-ports 41919"
            ),
            "{s}"
        );
        assert!(
            s.contains("iptables -I OUTPUT 1 -d 198.19.0.0/16 -j DROP"),
            "{s}"
        );
        assert!(s.find("-tree-relay").unwrap() < s.find("exec unshare").unwrap());
        assert!(s.contains("--ctorigdst 198.19.0.0/16 -j ACCEPT"), "{s}");
        // The relay's own loopback traffic is accepted, a redirected
        // connection is not (its original destination decides).
        assert!(
            s.contains("-o lo -m conntrack ! --ctstate DNAT -j ACCEPT"),
            "{s}"
        );
        // pasta's DNS forward is open on 53 (no legacy verdict line).
        assert!(
            s.contains(
                "-p udp -m conntrack --ctorigdst 169.254.1.53/32 --ctorigdstport 53 -j ACCEPT"
            ),
            "{s}"
        );
        assert!(!s.contains("-d 169.254.1.53/32 -p udp --dport 53"), "{s}");
        // The host's own addresses, every address local to the namespace,
        // metadata and the private ranges are closed.
        assert!(s.contains("--ctorigdst 10.0.1.5/32 -j DROP"), "{s}");
        assert!(
            s.contains("-m addrtype --dst-type LOCAL -m conntrack ! --ctstate DNAT -j DROP"),
            "{s}"
        );
        assert!(s.contains("--ctorigdst 169.254.169.254/32 -j DROP"), "{s}");
        assert!(s.contains("--ctorigdst 10.0.0.0/8 -j DROP"), "{s}");
        // The daemon's port on every local address.
        assert!(
            s.contains(
                "-p tcp -m addrtype --dst-type LOCAL -m conntrack ! --ctstate DNAT --ctorigdstport 4100 -j DROP"
            ),
            "{s}"
        );
    }

    #[test]
    fn qmp_never_listens_where_the_guest_can_reach_it() {
        assert_eq!(
            qmp_addr_of(Some("unix:/s/vm1/qmp.sock"), Some(4444)).unwrap(),
            "unix:/s/vm1/qmp.sock"
        );
        assert_eq!(qmp_addr_of(None, Some(4444)).unwrap(), "127.0.0.1:4444");
        assert!(qmp_addr_of(None, None).is_err());
        let a = qmp_listen(Path::new("/s/vm1"), "vm1");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let path = PathBuf::from(a.strip_prefix("unix:").unwrap());
            assert!(
                !path.starts_with("/s/vm1"),
                "never under the VM's renamable folder"
            );
            assert!(path.as_os_str().len() < 104, "{}", path.display());
            let dir = path.parent().unwrap();
            let mode = std::fs::metadata(dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "private folder");
            assert_ne!(
                a,
                qmp_listen(Path::new("/s/vm1"), "vm1"),
                "a fresh name each run"
            );
        }
        #[cfg(windows)]
        assert!(a.starts_with("pipe:cua-qmp-"), "{a}");
        let (p, q) = (vnc_password(), vnc_password());
        assert_eq!(p.len(), 8);
        assert_ne!(p, q, "a password per run");
        assert_ne!(random_token(16), random_token(16));
    }

    #[test]
    fn a_vm_with_a_policy_runs_in_a_namespace_that_holds_it() {
        let rules = crate::egress::EgressPolicy {
            allow: vec!["1.1.1.1".into()],
            deny: vec!["all".into()],
        }
        .parse()
        .unwrap();
        let s = netns_script(&rules, true);
        // The rules, on OUTPUT (QEMU itself opens the guest's
        // connections), then QEMU: never the other way round.
        let rules_at = s.find("iptables-restore --noflush").expect("rules");
        let exec_at = s.find("exec unshare -m").expect("exec");
        assert!(rules_at < exec_at, "{s}");
        assert!(s.contains("iptables -C OUTPUT -j CUA_EGRESS"), "{s}");
        assert!(
            s.contains("-A CUA_EGRESS -m conntrack --ctorigdst 1.1.1.1/32 -j ACCEPT"),
            "{s}"
        );
        // The guest's resolver (10.0.2.3) is blocked by `all`, through
        // pasta's DNS forward, which QEMU's resolv.conf names.
        assert!(
            s.contains("-A CUA_EGRESS -d 169.254.1.53/32 -p udp --dport 53 -j DROP"),
            "{s}"
        );
        assert!(
            s.contains("printf 'nameserver 169.254.1.53\\n' > \"$PWD/resolv.conf\""),
            "{s}"
        );
        assert!(s.contains(
            "exec unshare -m sh -c 'mount --bind \"$0\" /etc/resolv.conf && exec \"$@\"' \"$PWD/resolv.conf\" \"$@\""
        ), "{s}");
        let allowed = crate::egress::EgressPolicy {
            allow: vec!["10.0.2.3".into()],
            deny: vec!["all".into()],
        }
        .parse()
        .unwrap();
        assert!(
            netns_script(&allowed, true).contains("-d 169.254.1.53/32 -p udp --dport 53 -j ACCEPT")
        );
        let a = netns_pasta_args(&[4000, 5901], &[], false);
        assert!(a.windows(2).any(|w| w[0] == "-T" && w[1] == "none"));
        let open = netns_pasta_args(&[4000], &[5432, 3000], false);
        assert!(
            open.windows(2).any(|w| w[0] == "-T" && w[1] == "5432,3000"),
            "{open:?}"
        );
        let has = |pair: [&str; 2]| a.windows(2).any(|w| w[0] == pair[0] && w[1] == pair[1]);
        assert!(has(["-t", "127.0.0.1/4000:4000"]) && has(["-t", "127.0.0.1/5901:5901"]));
        assert!(has(["--dns-forward", "169.254.1.53"]));
        assert!(
            a.contains(&"--no-map-gw".to_string()),
            "no way to the host's loopback"
        );
        assert_eq!(a[a.len() - 2..], ["--".to_string(), "/bin/sh".to_string()]);
        // An older pasta rejects the option: not passed unless supported.
        assert!(!a.contains(&"--host-lo-to-ns-lo".to_string()));
        // A newer one needs it, before the first forward.
        let new = netns_pasta_args(&[4000, 5901], &[], true);
        let at = |s: &str| new.iter().position(|x| x == s).unwrap();
        assert!(
            at("--host-lo-to-ns-lo") < at("127.0.0.1/4000:4000"),
            "{new:?}"
        );
        assert_eq!(new.len(), a.len() + 1);
        // cua's forwarder carries the ports: pasta forwards none, never
        // its default `auto` (every port the namespace listens on).
        let none = netns_pasta_args(&[], &[], false);
        assert!(
            none.windows(2).any(|w| w[0] == "-t" && w[1] == "none"),
            "{none:?}"
        );
        assert!(!none.iter().any(|x| x.starts_with("127.0.0.1/")));
    }

    #[test]
    fn parses_info_usernet() {
        // Captured from QEMU 11 while sshd was down, then up.
        let down = "Hub -1 (net0):\r\n  Protocol[State]    FD  Source Address  Port   Dest. Address  Port RecvQ SendQ\r\n  \
                    TCP[HOST_FORWARD]  18       127.0.0.1 52227       10.0.2.15    22     0     0\r\n  \
                    UDP[239 sec]       53       10.0.2.15  5355     224.0.0.252  5355     0     0\r\n";
        let up = "Hub -1 (net0):\r\n  Protocol[State]    FD  Source Address  Port   Dest. Address  Port RecvQ SendQ\r\n  \
                  TCP[ESTABLISHED]   56       127.0.0.1 52227       10.0.2.15    22     0     0\r\n  \
                  TCP[HOST_FORWARD]  18       127.0.0.1 52227       10.0.2.15    22     0     0\r\n";
        assert!(!usernet_established(down, 52227, 22));
        assert!(usernet_established(up, 52227, 22));
        assert!(!usernet_established(up, 52228, 22));
        assert!(!usernet_established(up, 52227, 80));
    }

    /// Admission counts VMs admitted moments ago (pending) and refuses with
    /// HostCapacity, saying which limit; a failed launch gives its slot back.
    #[test]
    fn a_recording_vm_counts_its_own_ram_file_once() {
        // A golden snapshot being recorded writes its RAM file (share=on):
        // that file is its RAM, not a shared one, so admission must not add
        // it on top of the guest's memory (a 4 GiB bake counted as 8 GiB
        // did not fit a 7.8 GiB CI runner).
        let rec = Memory::File {
            path: "/g/mem.ram".into(),
            shared: true,
        };
        assert_eq!(admission_file(&rec), None);
        let restore = Memory::File {
            path: "/g/mem.ram".into(),
            shared: false,
        };
        assert_eq!(admission_file(&restore), Some(PathBuf::from("/g/mem.ram")));
        assert_eq!(admission_file(&Memory::Ram), None);
    }

    #[test]
    fn admission_counts_pending_vms_and_refuses_with_host_capacity() {
        let d = tempfile::tempdir().unwrap();
        let cpus = crate::density::host_cpus();
        let r = QemuRuntime::new(QemuConfig {
            root: d.path().to_path_buf(),
            density: crate::density::DensityConfig {
                vcpu_overcommit: 1.0,
                // Memory is not what this test limits.
                max_rss_fraction: 1.0,
                min_available_mb: 1,
                enabled: true,
            },
            ..Default::default()
        });
        r.admit("a", cpus, 64, None).unwrap();
        let e = r.admit("b", 1, 64, None).unwrap_err();
        assert!(
            matches!(&e, VmmError::HostCapacity(m) if m.contains("VM CPU limit")),
            "{e}"
        );
        assert!(e.to_string().contains("CUA_VM_VCPU_OVERCOMMIT"), "{e}");
        // `a` failed to launch (or was stopped, or finished launching and now
        // counts what it measures): it holds nothing back as pending.
        r.release("a");
        assert!(r.density().pending.is_empty());
        r.admit("b", 1, 64, None).unwrap();
        // Admitting the same name again replaces its pending slot.
        r.admit("b", 1, 64, None).unwrap();
        assert_eq!(r.density().pending.len(), 1);
        let off = QemuRuntime::new(QemuConfig {
            root: d.path().to_path_buf(),
            density: crate::density::DensityConfig {
                enabled: false,
                ..Default::default()
            },
            ..Default::default()
        });
        off.admit("huge", 100_000, 1 << 30, None).unwrap();
    }

    #[test]
    fn checkpoints_of_vms_with_free_page_reporting_keep_ram_in_the_stream() {
        let snap = |ram_file: Option<PathBuf>, fpr: bool| MemorySnapshot {
            dir: PathBuf::from("/c"),
            ram_file,
            golden: false,
            one_shot: false,
            state_file: None,
            disk: None,
            free_page_reporting: fpr,
            headless: false,
            bulk: false,
        };
        assert!(
            needs_shared_ram(&snap(None, false)),
            "a plain stream is shared"
        );
        assert!(
            !needs_shared_ram(&snap(None, true)),
            "never under a balloon"
        );
        assert!(
            !needs_shared_ram(&snap(Some("/c/mem.ram".into()), false)),
            "already shared"
        );
    }

    #[test]
    fn free_page_reporting_only_where_qemu_returns_memory() {
        // Linux frees a discarded page; macOS QEMU's MADV_DONTNEED keeps it.
        assert!(free_page_reporting_default("linux", None));
        assert!(!free_page_reporting_default("macos", None));
        assert!(free_page_reporting_default("macos", Some("1")));
        assert!(!free_page_reporting_default("linux", Some("off")));
    }

    #[test]
    fn a_booting_guest_reports_small_free_blocks() {
        assert!(PAGE_REPORTING_PART.contains(&format!("echo {PAGE_REPORTING_ORDER} >")));
        let seed = crate::cloudinit::Seed::raw("vm1", "#cloud-config\nbootcmd:\n  - [true]\n")
            .with_part(PAGE_REPORTING_PART);
        // Both parts' bootcmd survive (lists are appended).
        assert!(seed.user_data.contains("[true]"), "{}", seed.user_data);
        assert!(seed.user_data.contains("page_reporting_order"));
        assert!(seed.user_data.contains("append"), "{}", seed.user_data);
        // Into an existing multipart: one archive with three parts.
        let three = seed.with_part("#cloud-config\nruncmd:\n  - [true]\n");
        assert_eq!(three.user_data.matches("--==cua-vmm-seed==--").count(), 1);
        assert_eq!(
            three
                .user_data
                .matches("Content-Type: text/cloud-config")
                .count(),
            3
        );
    }

    /// Every phase of a start (golden recording, restore, cold boot,
    /// probes) gets what is left of one budget, never the whole budget
    /// again: a spent budget leaves the next phase nothing, while any
    /// timeout error reports the whole budget rather than the leftover slice.
    #[tokio::test]
    async fn phases_of_a_start_share_one_readiness_budget() {
        let spec = StartSpec::new("w11", ImageSource::Existing)
            .ready_timeout(Duration::from_secs(1500))
            .probe(Probe::tcp(3211));
        let budget = Budget::new(spec.ready_timeout);
        let first = budget.spec(&spec).ready_timeout;
        assert!(first <= Duration::from_secs(1500) && first > Duration::from_secs(1499));
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(budget.spec(&spec).ready_timeout < first);
        assert_eq!(budget.spec(&spec).name, "w11");

        // An earlier phase (e.g. golden snapshot recording) exhausted the whole
        // 1500s budget: `wait_probes` is handed 0s left, yet the surfaced error
        // must still report 1500s instead of `was not ready after 0s`.
        let exhausted = Budget {
            deadline: tokio::time::Instant::now(),
            total: spec.ready_timeout,
        };
        assert_eq!(exhausted.spec(&spec).ready_timeout, Duration::ZERO);
        let tmp = tempfile::tempdir().unwrap();
        let r = rt(tmp.path());
        let st = QemuState {
            name: "w11".into(),
            kind: EntryKind::Instance,
            arch: Arch::Aarch64,
            os: GuestOs::Windows,
            disk: tmp.path().join("disk.qcow2"),
            disk_format: "qcow2".into(),
            install_iso: None,
            seed_iso: None,
            firmware: Firmware::Bios,
            cpus: 2,
            memory_mb: 4096,
            ports: BTreeMap::new(),
            vnc_display: None,
            qmp_port: None,
            qmp_socket: None,
            vnc_password: None,
            pid: Some(std::process::id()),
            process_id: ProcId::of(std::process::id()),
            accel: "hvf".into(),
            ssh: None,
            restrict_network: false,
            egress: None,
            network: None,
            netns: false,
            pasta_pid: None,
            gateway_control: Some(format!(
                "unix://{}",
                tmp.path().join("missing-gateway.sock").display()
            )),
            extra_args: vec![],
            snapshots: vec![],
            paused: false,
            source: None,
            created_at: 0,
            gpu: None,
            restore_from: None,
            memory: None,
            last_start: None,
            free_page_reporting: false,
            ram_file: None,
            headless: false,
            shared_memory: false,
            pinned: false,
            bulk: false,
            tpm: false,
            create_id: None,
        };
        let ep = r.endpoints_of(&st);
        let raw = r
            .wait_probes(&st, &ep, &exhausted.spec(&spec))
            .await
            .unwrap_err();
        assert!(
            matches!(raw, VmmError::Timeout { secs: 0, .. }),
            "raw wait_probes error should reflect 0s left: {raw:?}"
        );
        let reported = exhausted.report(raw);
        assert_eq!(
            reported.to_string(),
            "sandbox 'w11' was not ready after 1500s: probe Tcp { port: 3211 } never passed"
        );
        // Non-timeout errors pass through untouched, and a true 0s budget stays 0s.
        assert!(matches!(
            exhausted.report(VmmError::other("boom")),
            VmmError::Other(m) if m == "boom"
        ));
        let zero = Budget::new(Duration::ZERO);
        assert_eq!(zero.spec(&spec).ready_timeout, Duration::ZERO);
        assert_eq!(
            zero.report(VmmError::Timeout {
                name: "w11".into(),
                secs: 0,
                detail: "probe Tcp { port: 3211 } never passed".into(),
            })
            .to_string(),
            "sandbox 'w11' was not ready after 0s: probe Tcp { port: 3211 } never passed"
        );
    }

    #[test]
    fn no_desktop_means_no_display_hardware() {
        let s = StartSpec::new("a", ImageSource::Existing);
        assert!(!no_desktop(&s));
        assert!(no_desktop(&s.clone().env("CUA_ENV_NO_DESKTOP", "true")));
        assert!(no_desktop(&s.clone().env("CUA_ENV_NO_DESKTOP", " 1 ")));
        assert!(!no_desktop(&s.env("CUA_ENV_NO_DESKTOP", "false")));
    }

    #[tokio::test]
    async fn delete_if_owned_and_start_respect_create_id() {
        let tmp = tempfile::tempdir().unwrap();
        let r = QemuRuntime::new(QemuConfig {
            root: tmp.path().to_path_buf(),
            preflight_tools: false,
            ..Default::default()
        });
        assert_eq!(
            r.delete_if_owned("missing", "c1").await.unwrap(),
            DeleteOwned::NotFound
        );
        let dir = r.dir("vm1");
        std::fs::create_dir_all(&dir).unwrap();
        let mut st = test_instance_state("vm1", &dir, false);
        st.create_id = Some("create-a".into());
        r.save(&st).unwrap();
        // Wrong create_id cannot delete or overwrite.
        assert_eq!(
            r.delete_if_owned("vm1", "create-b").await.unwrap(),
            DeleteOwned::NotOwned
        );
        assert!(r.dir("vm1").exists());
        let spec = StartSpec::new("vm1", ImageSource::Existing).label(LABEL_CREATE, "create-b");
        assert!(matches!(
            r.start(&spec).await,
            Err(VmmError::AlreadyExists(ref n)) if n == "vm1"
        ));
        // Unlabelled state is NotOwned.
        st.create_id = None;
        r.save(&st).unwrap();
        assert_eq!(
            r.delete_if_owned("vm1", "create-a").await.unwrap(),
            DeleteOwned::NotOwned
        );
        // Matching create_id deletes.
        st.create_id = Some("create-a".into());
        r.save(&st).unwrap();
        assert_eq!(
            r.delete_if_owned("vm1", "create-a").await.unwrap(),
            DeleteOwned::Deleted
        );
        assert!(!r.dir("vm1").exists());
    }

    #[tokio::test]
    async fn missing_instance_and_bad_names() {
        let tmp = tempfile::tempdir().unwrap();
        // What a start says before any QEMU tool is needed: the same on a
        // host without them (CI's unit runners).
        let r = QemuRuntime::new(QemuConfig {
            root: tmp.path().to_path_buf(),
            preflight_tools: false,
            ..Default::default()
        });
        assert!(matches!(r.status("nope").await, Err(VmmError::NotFound(_))));
        assert!(matches!(
            r.start(&StartSpec::new("nope", ImageSource::Existing))
                .await,
            Err(VmmError::NotFound(_))
        ));
        assert!(matches!(
            r.fork("x", "bad name").await,
            Err(VmmError::Invalid(_))
        ));
        let err = r
            .start(&StartSpec::new("o", ImageSource::oci("example.com/x:1")))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("DiskResolver"));
    }

    #[tokio::test]
    async fn windows_installs_qemu_with_winget_or_says_how() {
        let calls = std::sync::Mutex::new(Vec::new());
        windows_install(Some(PathBuf::from("winget")), async |program, args| {
            calls.lock().unwrap().push((
                program.to_string(),
                args.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
            ));
            Ok(String::new())
        })
        .await
        .unwrap();
        let calls = calls.into_inner().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "winget");
        assert!(calls[0].1.contains(&WINDOWS_QEMU_WINGET_ID.to_string()));
        assert!(calls[0].1.contains(&"--silent".to_string()));
        let err = windows_install(None, async |_, _| Ok(String::new()))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("winget"), "{err}");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn install_without_sudo_runs_local_script() {
        let calls = std::sync::Mutex::new(Vec::new());
        install_qemu_with(
            Some((QemuPackageManager::Apt, PathBuf::from("apt-get"))),
            || false,
            async |program, args| {
                calls.lock().unwrap().push((
                    program.to_string(),
                    args.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
                ));
                Ok(String::new())
            },
        )
        .await
        .unwrap();
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "sh");
        assert_eq!(calls[0].1[1], include_str!("install-local.sh"));
        assert_eq!(calls[0].1[3], host::cua_home().to_string_lossy());
        assert!(calls.iter().all(|(program, _)| program != "sudo"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn install_with_sudo_preserves_package_commands() {
        let calls = std::sync::Mutex::new(Vec::new());
        install_qemu_with(
            Some((QemuPackageManager::Apt, PathBuf::from("apt-get"))),
            || true,
            async |program, args| {
                assert_eq!(program, "sudo");
                calls
                    .lock()
                    .unwrap()
                    .push(args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
                Ok(String::new())
            },
        )
        .await
        .unwrap();
        let expected: Vec<Vec<String>> = QemuPackageManager::Apt
            .commands("apt-get")
            .iter()
            .map(|args| args.iter().map(|a| a.to_string()).collect())
            .collect();
        assert_eq!(*calls.lock().unwrap(), expected);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn local_installer_fixtures() {
        let python = std::process::Command::new("python3")
            .arg("--version")
            .output();
        if python.is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
            return;
        }
        assert!(
            std::process::Command::new("python3")
                .arg(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/install_local.py"
                ))
                .status()
                .unwrap()
                .success()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_launch_refuses_unopenable_kvm_and_falls_back_when_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let r = rt(tmp.path());
        let denied = Err(std::io::ErrorKind::PermissionDenied.into());
        let error = r
            .accel_for_with(Arch::host(), &denied, || true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("permission denied"), "{error}");
        assert!(error.contains("sudo usermod -aG kvm \"$USER\""), "{error}");
        assert_eq!(
            r.accel_for_with(Arch::host(), &denied, || false).unwrap(),
            "tcg"
        );
        let missing = Err(std::io::ErrorKind::NotFound.into());
        assert_eq!(r.accel_for(Arch::host(), &missing).unwrap(), "tcg");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn required_kvm_refuses_tcg_instead_of_falling_back() {
        let tmp = tempfile::tempdir().unwrap();
        let r = rt(tmp.path());
        let missing = Err(std::io::ErrorKind::NotFound.into());
        assert_eq!(
            r.accel_for_policy(Arch::host(), &missing, || true, false)
                .unwrap(),
            "tcg"
        );
        let error = r
            .accel_for_policy(Arch::host(), &missing, || true, true)
            .unwrap_err()
            .to_string();
        assert!(error.contains(KVM_REQUIRED_ENV), "{error}");
        assert!(error.contains("/dev/kvm is missing"), "{error}");
        assert_eq!(
            r.accel_for_policy(Arch::host(), &Ok(()), || true, true)
                .unwrap(),
            "kvm"
        );
    }

    #[test]
    fn only_a_qmp_timeout_counts_as_a_stalled_kvm_launch() {
        assert!(kvm_stalled(&VmmError::Qmp(
            "timed out waiting for QEMU".into()
        )));
        assert!(!kvm_stalled(&VmmError::Qmp(
            "connection closed by QEMU".into()
        )));
        assert!(!kvm_stalled(&VmmError::other(
            "qemu started but VM status is 'paused'"
        )));
    }

    #[test]
    fn explicit_tcg_override_is_allowed() {
        let tmp = tempfile::tempdir().unwrap();
        let r = QemuRuntime::new(QemuConfig {
            root: tmp.path().to_path_buf(),
            accel: Some("tcg".into()),
            ..Default::default()
        });
        let denied = Err(std::io::ErrorKind::PermissionDenied.into());
        assert_eq!(r.accel_for(Arch::host(), &denied).unwrap(), "tcg");
    }

    /// Records the credentials each resolve got.
    struct SeenCreds(std::sync::Mutex<Vec<Option<String>>>);

    #[async_trait]
    impl DiskResolver for SeenCreds {
        async fn resolve(&self, _: &str, _: Arch) -> Result<PathBuf> {
            Err(VmmError::invalid("resolve without credentials"))
        }
        async fn resolve_with_credentials(
            &self,
            _: &str,
            _: Arch,
            creds: Option<&RegistryCredentials>,
        ) -> Result<PathBuf> {
            self.0
                .lock()
                .unwrap()
                .push(creds.map(|c| c.username.clone()));
            Err(VmmError::invalid("stop here"))
        }
    }

    #[tokio::test]
    async fn oci_pulls_get_the_registry_credentials_for_their_registry_only() {
        let tmp = tempfile::tempdir().unwrap();
        let seen = Arc::new(SeenCreds(Default::default()));
        let r = QemuRuntime::new(QemuConfig {
            root: tmp.path().to_path_buf(),
            resolver: Some(seen.clone()),
            preflight_tools: false,
            ..Default::default()
        });
        let mut spec = StartSpec::new("p1", ImageSource::oci("ghcr.io/me/private:1"));
        spec.registry_auth = Some(RegistryCredentials::new("me", "pw").for_registry("ghcr.io"));
        let _ = r.start(&spec).await;
        // Other registry: no credentials leak to it.
        let mut other = StartSpec::new("p2", ImageSource::oci("quay.io/x/y:1"));
        other.registry_auth = spec.registry_auth.clone();
        let _ = r.start(&other).await;
        // Unscoped credentials apply to the image's registry.
        let mut unscoped = StartSpec::new("p3", ImageSource::oci("quay.io/x/y:1"));
        unscoped.registry_auth = Some(RegistryCredentials::new("u", "pw"));
        let _ = r.start(&unscoped).await;
        assert_eq!(
            *seen.0.lock().unwrap(),
            vec![Some("me".to_string()), None, Some("u".to_string())]
        );
    }

    #[tokio::test]
    async fn windows_env_is_refused_before_anything_is_created() {
        let tmp = tempfile::tempdir().unwrap();
        let r = QemuRuntime::new(QemuConfig {
            root: tmp.path().to_path_buf(),
            preflight_tools: false,
            ..Default::default()
        });
        let disk = tmp.path().join("win.qcow2");
        std::fs::write(&disk, b"not really a disk").unwrap();
        let mut spec = StartSpec::new("w1", ImageSource::disk(&disk));
        spec.os = GuestOs::Windows;
        spec.env.insert("FOO".into(), "bar".into());
        let err = r.start(&spec).await.unwrap_err();
        assert!(matches!(err, VmmError::Unsupported { .. }), "{err}");
        assert!(
            matches!(r.load("w1"), Err(VmmError::NotFound(_))),
            "no state left"
        );
        // Host-injected CUA_MESH alone passes the preboot env guard (reaching
        // the missing-instance lookup instead of Unsupported), while adding an
        // explicit workload variable is still refused before anything is created.
        let mut infra = StartSpec::new("w-mesh", ImageSource::Existing)
            .os(GuestOs::Windows)
            .arch(Arch::X86_64);
        infra.env.insert("CUA_ENV_TOKEN".into(), "tok".into());
        infra.env.insert("CUA_MESH".into(), "prefer".into());
        let err = r.start(&infra).await.unwrap_err();
        assert!(matches!(err, VmmError::NotFound(_)), "{err}");
        infra.env.insert("FOO".into(), "bar".into());
        let err = r.start(&infra).await.unwrap_err();
        assert!(matches!(err, VmmError::Unsupported { .. }), "{err}");
    }

    #[tokio::test]
    async fn a_resolver_without_auth_refuses_credentials() {
        struct Plain;
        #[async_trait]
        impl DiskResolver for Plain {
            async fn resolve(&self, _: &str, _: Arch) -> Result<PathBuf> {
                Ok(PathBuf::from("/nonexistent"))
            }
        }
        let creds = RegistryCredentials::new("me", "pw");
        let err = Plain
            .resolve_with_credentials("ghcr.io/me/x:1", Arch::host(), Some(&creds))
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                VmmError::Unsupported {
                    backend: "qemu",
                    ..
                }
            ),
            "{err}"
        );
        assert!(
            Plain
                .resolve_with_credentials("ghcr.io/me/x:1", Arch::host(), None)
                .await
                .is_ok()
        );
    }

    struct LowUnder(PathBuf, u64);

    impl crate::disk::SpaceProbe for LowUnder {
        fn space(&self, path: &Path) -> std::io::Result<crate::disk::Space> {
            let available = if path.starts_with(&self.0) {
                self.1
            } else {
                500 * crate::disk::GIB
            };
            Ok(crate::disk::Space {
                available,
                total: 500 * crate::disk::GIB,
            })
        }
    }

    struct CountingResolver(std::sync::atomic::AtomicUsize);

    #[async_trait]
    impl DiskResolver for CountingResolver {
        async fn resolve(&self, _: &str, _: Arch) -> Result<PathBuf> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(VmmError::invalid("stop here"))
        }
    }

    // On Apple Silicon the x64 Windows image can only run under TCG.
    // The resolver is the observable pull boundary, and deliberately stops
    // before any disk, network request or VM is created.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[tokio::test]
    async fn cross_arch_windows_is_refused_before_resolving_the_image() {
        use std::sync::atomic::Ordering;

        let tmp = tempfile::tempdir().unwrap();
        let resolver = Arc::new(CountingResolver(Default::default()));
        let r = QemuRuntime::new(QemuConfig {
            root: tmp.path().join("runtime"),
            resolver: Some(resolver.clone()),
            preflight_tools: false,
            ..Default::default()
        });
        let spec = StartSpec::new("win-x64", ImageSource::oci("example.invalid/windows:2022"))
            .os(GuestOs::Windows)
            .arch(Arch::X86_64);
        let err = r.start(&spec).await.unwrap_err();
        let pulls = resolver.0.load(Ordering::SeqCst);
        eprintln!("x64 Windows: resolver calls={pulls}; {err}");
        if software_emulation_allowed() {
            assert_eq!(pulls, 1, "{err}");
            assert!(err.to_string().contains("stop here"), "{err}");
        } else {
            assert_eq!(pulls, 0, "{err}");
            assert!(
                err.to_string().contains(ALLOW_EMULATION_ENV)
                    && err.to_string().contains("windows:11"),
                "{err}"
            );
        }
        assert!(matches!(r.load("win-x64"), Err(VmmError::NotFound(_))));

        // Native-architecture Windows and cross-architecture Linux can still
        // reach the same resolver, as can an explicitly requested accelerator.
        for (name, os, arch) in [
            ("win-arm", GuestOs::Windows, Arch::Aarch64),
            ("linux-x64", GuestOs::Linux, Arch::X86_64),
        ] {
            let before = resolver.0.load(Ordering::SeqCst);
            let err = r
                .start(
                    &StartSpec::new(name, ImageSource::oci("example.invalid/control:1"))
                        .os(os)
                        .arch(arch),
                )
                .await
                .unwrap_err();
            let delta = resolver.0.load(Ordering::SeqCst) - before;
            eprintln!("{name}: resolver calls={delta}; {err}");
            assert_eq!(delta, 1, "{err}");
            assert!(err.to_string().contains("stop here"), "{err}");
        }

        let explicit = QemuRuntime::new(QemuConfig {
            root: tmp.path().join("explicit"),
            resolver: Some(resolver.clone()),
            preflight_tools: false,
            accel: Some("tcg".into()),
            ..Default::default()
        });
        let before = resolver.0.load(Ordering::SeqCst);
        let err = explicit.start(&spec).await.unwrap_err();
        let delta = resolver.0.load(Ordering::SeqCst) - before;
        eprintln!("explicit TCG: resolver calls={delta}; {err}");
        assert_eq!(delta, 1, "{err}");
        assert!(err.to_string().contains("stop here"), "{err}");
    }

    #[tokio::test]
    async fn a_full_disk_fails_before_the_pull_and_overlays_need_less_than_blank_disks() {
        let tmp = tempfile::tempdir().unwrap();
        let resolver = Arc::new(CountingResolver(Default::default()));
        let r = QemuRuntime::new(QemuConfig {
            root: tmp.path().to_path_buf(),
            resolver: Some(resolver.clone()),
            preflight_tools: false,
            ..Default::default()
        });
        let min_free = crate::disk::CacheConfig::load().min_free;
        let set_available = |bytes| {
            crate::disk::set_probe(Some(Arc::new(LowUnder(tmp.path().to_path_buf(), bytes))))
        };

        set_available(min_free + crate::disk::GIB / 2);
        let err = r
            .start(&StartSpec::new("full", ImageSource::oci("ghcr.io/x/y:1")))
            .await
            .unwrap_err();
        let pulls = resolver.0.load(std::sync::atomic::Ordering::SeqCst);

        set_available(min_free + 2 * crate::disk::GIB);
        let backing = tmp.path().join("base.qcow2");
        std::fs::write(&backing, b"not really a disk").unwrap();
        let spec = StartSpec::new("o1", ImageSource::disk(&backing));
        let overlay = r
            .create_instance(
                "o1",
                Some(&AdmittedDisk::admit(&backing).unwrap()),
                None,
                &spec,
                None,
            )
            .await
            .err();
        let blank = r.create_instance("b1", None, None, &spec, None).await.err();
        crate::disk::set_probe(None);

        assert!(matches!(err, VmmError::InsufficientDisk(_)), "{err}");
        assert_eq!(pulls, 0, "nothing is pulled when the overlay cannot fit");
        assert!(
            !matches!(overlay, Some(VmmError::InsufficientDisk(_))),
            "{overlay:?}"
        );
        assert!(
            matches!(blank, Some(VmmError::InsufficientDisk(_))),
            "{blank:?}"
        );
    }

    #[test]
    fn missing_qemu_tools_name_what_is_missing_with_a_host_hint() {
        use host::HostOs;
        let none = |_: &str| None;
        let all = |t: &str| Some(PathBuf::from(t));
        assert!(missing_tools(Arch::X86_64, HostOs::Windows, all).is_none());
        // A Windows PC: nothing cua can install; says how, and the way out.
        let err = missing_tools(Arch::X86_64, HostOs::Windows, none).unwrap();
        assert!(matches!(err, VmmError::Missing { .. }), "{err}");
        assert_eq!(
            err.to_string(),
            format!("QEMU (qemu-system-x86_64, qemu-img) is not available: {WINDOWS_QEMU_HINT}")
        );
        assert!(err.to_string().contains("create a Linux Space"));
        // Only qemu-img missing (a bare qemu-system on PATH).
        let no_img = |t: &str| (t != "qemu-img").then(|| PathBuf::from(t));
        let err = missing_tools(Arch::X86_64, HostOs::Linux, no_img).unwrap();
        assert!(
            err.to_string()
                .starts_with("QEMU (qemu-img) is not available: install QEMU")
        );
        assert!(err.to_string().contains("brew install qemu"));
    }

    #[tokio::test]
    async fn a_new_vm_without_qemu_fails_before_its_image_is_pulled() {
        let os = host::HostOs::current();
        if missing_tools(Arch::host(), os, host::which).is_none() {
            eprintln!("QEMU is installed here; the refusal is covered by missing_tools");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let resolver = Arc::new(CountingResolver(Default::default()));
        let r = QemuRuntime::new(QemuConfig {
            root: tmp.path().to_path_buf(),
            resolver: Some(resolver.clone()),
            ..Default::default()
        });
        let mut spec = StartSpec::new("win", ImageSource::oci("ghcr.io/trycua/windows:2022"));
        spec.os = GuestOs::Windows;
        let err = r.start(&spec).await.unwrap_err();
        assert!(matches!(err, VmmError::Missing { .. }), "{err}");
        assert_eq!(
            resolver.0.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "nothing is pulled"
        );
        assert!(matches!(r.load("win"), Err(VmmError::NotFound(_))));
    }

    fn recording(
        calls: &std::sync::Mutex<Vec<String>>,
        group: &'static str,
        failing: &'static str,
    ) -> impl AsyncFn(&str, &[&str]) -> Result<String> {
        async move |program: &str, args: &[&str]| {
            calls
                .lock()
                .unwrap()
                .push(format!("{program} {}", args.join(" ")));
            match program {
                "stat" => Ok(format!("{group}\n")),
                "id" => Ok("alice\n".to_string()),
                _ if args.contains(&failing) => {
                    Err(VmmError::PermissionDenied("a password is required".into()))
                }
                _ => Ok(String::new()),
            }
        }
    }

    fn denied() -> std::io::Result<()> {
        Err(std::io::ErrorKind::PermissionDenied.into())
    }

    fn denied_until_setfacl(
        calls: &std::sync::Mutex<Vec<String>>,
    ) -> impl Fn() -> std::io::Result<()> {
        move || match calls.lock().unwrap().iter().any(|c| c.contains("setfacl")) {
            true => Ok(()),
            false => denied(),
        }
    }

    #[tokio::test]
    async fn denied_kvm_adds_the_user_to_the_kvm_group_then_grants_it_now() {
        let calls = Default::default();
        let note = grant_kvm(
            denied_until_setfacl(&calls),
            Some("bob".into()),
            false,
            recording(&calls, "kvm", ""),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            calls.into_inner().unwrap(),
            [
                "stat -c %G /dev/kvm",
                "sudo -n usermod -aG kvm bob",
                "sudo -n setfacl -m u:bob:rw /dev/kvm",
            ]
        );
        assert_eq!(note, "added bob to the kvm group and granted /dev/kvm now");
    }

    #[tokio::test]
    async fn a_failed_setfacl_still_adds_the_group_with_a_relogin_note() {
        let calls = Default::default();
        let note = grant_kvm(
            denied_until_setfacl(&calls),
            Some("bob".into()),
            false,
            recording(&calls, "kvm", "setfacl"),
        )
        .await
        .unwrap()
        .unwrap();
        let calls = calls.into_inner().unwrap();
        assert!(calls.contains(&"sudo -n usermod -aG kvm bob".to_string()));
        assert!(note.starts_with("added bob to the kvm group; "), "{note}");
        assert!(note.contains("log out and back in"), "{note}");
        assert!(note.contains("newgrp kvm"), "{note}");
    }

    #[tokio::test]
    async fn kvm_still_denied_after_setfacl_keeps_the_relogin_note() {
        let calls = Default::default();
        let note = grant_kvm(
            denied,
            Some("bob".into()),
            false,
            recording(&calls, "kvm", ""),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            calls.into_inner().unwrap().last().unwrap(),
            "sudo -n setfacl -m u:bob:rw /dev/kvm"
        );
        assert!(note.contains("log out and back in"), "{note}");
    }

    #[tokio::test]
    async fn an_empty_user_falls_back_to_id_un() {
        let calls = Default::default();
        let note = grant_kvm(
            denied_until_setfacl(&calls),
            Some(String::new()),
            false,
            recording(&calls, "kvm", ""),
        )
        .await
        .unwrap()
        .unwrap();
        let calls = calls.into_inner().unwrap();
        assert!(calls.contains(&"id -un".to_string()), "{calls:?}");
        assert!(calls.contains(&"sudo -n usermod -aG kvm alice".to_string()));
        assert!(note.starts_with("added alice "), "{note}");
    }

    #[tokio::test]
    async fn denied_kvm_without_sudo_is_an_error_naming_the_usermod_fix() {
        let calls = Default::default();
        let err = grant_kvm(
            denied,
            Some("bob".into()),
            false,
            recording(&calls, "kvm", "usermod"),
        )
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), host::kvm_hint(&denied().unwrap_err()));
        assert!(err.to_string().contains("sudo usermod -aG kvm"), "{err}");
        let calls = calls.into_inner().unwrap();
        assert!(!calls.iter().any(|c| c.contains("setfacl")), "{calls:?}");
    }

    #[tokio::test]
    async fn kvm_owned_by_another_group_is_the_hint_without_sudo() {
        let calls = Default::default();
        let err = grant_kvm(
            denied,
            Some("bob".into()),
            false,
            recording(&calls, "root", ""),
        )
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), host::kvm_hint(&denied().unwrap_err()));
        let calls = calls.into_inner().unwrap();
        assert!(!calls.iter().any(|c| c.starts_with("sudo")), "{calls:?}");
    }

    #[tokio::test]
    async fn missing_kvm_runs_nothing_and_is_only_a_note() {
        let calls = Default::default();
        let missing = || Err(std::io::ErrorKind::NotFound.into());
        let note = grant_kvm(
            missing,
            Some("bob".into()),
            false,
            recording(&calls, "kvm", ""),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(note.contains("/dev/kvm is missing"), "{note}");
        assert!(calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn dry_run_only_says_it_would_add_the_user_and_grant_kvm() {
        let calls = Default::default();
        let note = grant_kvm(
            denied,
            Some("bob".into()),
            true,
            recording(&calls, "kvm", ""),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            note.starts_with("would: add bob to the kvm group"),
            "{note}"
        );
        assert!(note.contains("grant it /dev/kvm now (setfacl)"), "{note}");
        assert!(calls.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn pool_alias_follows_the_claim_rename_and_is_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("qemu");
        let r = rt(&root);
        let member = root.join("cua-pool-a");
        std::fs::create_dir_all(&member).unwrap();
        std::fs::write(member.join("disk.qcow2"), b"d").unwrap();
        r.point_alias("cua-pool-a", &member).unwrap();
        let via = r.run_link("cua-pool-a").join("disk.qcow2");
        assert_eq!(std::fs::read(&via).unwrap(), b"d");

        // A claim renames the directory and re-points the alias: the path
        // QEMU was started with still resolves to the same file.
        let claimed = root.join("space-1");
        std::fs::rename(&member, &claimed).unwrap();
        assert!(!via.exists(), "dangling until re-pointed");
        r.point_alias("cua-pool-a", &claimed).unwrap();
        assert_eq!(std::fs::read(&via).unwrap(), b"d");
        // The alias dir is not a VM.
        assert!(r.all_states().unwrap().is_empty());

        // Aliases of other VMs stay; this one goes with its QEMU.
        let other = root.join("cua-pool-b");
        std::fs::create_dir_all(&other).unwrap();
        r.point_alias("cua-pool-b", &other).unwrap();
        r.drop_aliases(Some(&claimed));
        assert!(std::fs::symlink_metadata(r.run_link("cua-pool-a")).is_err());
        assert!(r.run_link("cua-pool-b").exists());
        // A dangling alias (its VM deleted) is swept by the next sweep.
        std::fs::remove_dir_all(&other).unwrap();
        r.drop_aliases(None);
        assert!(std::fs::symlink_metadata(r.run_link("cua-pool-b")).is_err());
    }

    /// The bug behind `bdrv_inactivate_all() failed (-1)`: a claimed pool
    /// member could not migrate its memory to a file (checkpoint, fork) while
    /// running, because QEMU re-opens the images by the path it started
    /// with and a claim had renamed the directory. Boots a real (blank-disk)
    /// QEMU as a pool member, claims it and migrates it. Needs
    /// `qemu-system-x86_64` and `qemu-img` (KVM when present, else TCG).
    #[cfg(all(unix, target_arch = "x86_64"))]
    #[tokio::test]
    async fn claimed_pool_member_can_migrate_its_memory_to_a_file() {
        if img::qemu_img().is_err() || host::which("qemu-system-x86_64").is_none() {
            eprintln!("qemu missing; skipping");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("qemu");
        let r = rt(&root);
        let blank = tmp.path().join("blank.qcow2");
        img::create_blank(&blank, 1).await.unwrap();
        let member = format!("{POOL_MEMBER_PREFIX}t{}", std::process::id());
        let mut spec = StartSpec::new(&member, ImageSource::disk(&blank))
            .cpus(1)
            .memory_mb(256);
        spec.pool_member = true;
        r.start(&spec).await.unwrap();
        let space = format!("claimed-{}", std::process::id());
        r.claim(&member, &space, &ClaimIdentity::default())
            .await
            .unwrap();
        assert!(!r.dir(&member).exists(), "the claim renamed the directory");

        let result = async {
            let mut q = r.qmp(&space).await.map_err(|e| e.to_string())?;
            q.set_migrate_capabilities(&[("x-ignore-shared", false)])
                .await
                .map_err(|e| e.to_string())?;
            q.migrate_to_file(&tmp.path().join("state"), Duration::from_secs(120))
                .await
                .map_err(|e| e.to_string())
        }
        .await;
        r.delete(&space).await.unwrap();
        assert!(
            std::fs::symlink_metadata(r.run_link(&member)).is_err(),
            "the alias goes with the VM"
        );
        result.unwrap();
    }
}

/// What a recorded pid is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tpm {
    /// The swtpm of that record.
    Ours,
    /// Not alive, or something else now (a reused pid, a zombie).
    Gone,
    /// Alive, but `ps` cannot say what it is: never signalled.
    Unknown,
}

/// Whether `pid` is the swtpm launched with `record` for `tpm_dir`.
fn swtpm_state(pid: u32, record: &Path, tpm_dir: &Path) -> Tpm {
    if pid < 2 {
        return Tpm::Gone;
    }
    let Some(cmd) = host::pid_command(pid) else {
        return if host::pid_alive(pid) {
            Tpm::Unknown
        } else {
            Tpm::Gone
        };
    };
    // The shared pidfile earlier builds passed, spelled as they spelled it.
    let file = if record.file_name().is_some_and(|n| n == "swtpm.pid") {
        format!("file={}/../swtpm.pid", tpm_dir.display())
    } else {
        format!("file={}", record.display())
    };
    let dir = format!("dir={}", tpm_dir.display());
    // Linux keeps argument boundaries (and a path with spaces): the program
    // and arguments must be exactly ours. Elsewhere the program is the text
    // before the `socket` subcommand.
    let (is_swtpm, ours) = if let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) {
        let args: Vec<&[u8]> = raw.split(|b| *b == 0).collect();
        let exe = std::str::from_utf8(args[0]).unwrap_or_default();
        (
            Path::new(exe).file_name().is_some_and(|n| n == "swtpm"),
            args.contains(&file.as_bytes()) && args.contains(&dir.as_bytes()),
        )
    } else {
        text_identity(&cmd, &file, &dir)
    };
    if is_swtpm && ours {
        Tpm::Ours
    } else {
        Tpm::Gone
    }
}

/// Without argument boundaries the record and directory must be the last
/// options, in the launch script's order, so no longer path (`tpm -backup`,
/// `tpm backup`) can pass for it.
fn names_dir_text(cmd: &str, file: &str, dir: &str) -> bool {
    cmd.ends_with(&format!("--pid {file} --tpmstate {dir}"))
}

/// (is swtpm, is this launch's) from `ps` text: the program is the text
/// before the `socket` subcommand.
fn text_identity(cmd: &str, file: &str, dir: &str) -> (bool, bool) {
    let exe = cmd.split_once(" socket ").map_or_else(
        || cmd.split_whitespace().next().unwrap_or_default(),
        |(e, _)| e,
    );
    (
        Path::new(exe).file_name().is_some_and(|n| n == "swtpm"),
        names_dir_text(cmd, file, dir),
    )
}

/// The pid a swtpm record holds.
/// A vanished record is `None`; an unreadable or malformed one is an error,
/// never "no TPM".
fn record_pid(record: &Path) -> Result<Option<u32>> {
    let text = match std::fs::read_to_string(record) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        r => r?,
    };
    text.trim().parse::<u32>().map(Some).map_err(|_| {
        VmmError::other(format!(
            "the swtpm record {} is malformed; remove it once its TPM is gone",
            record.display()
        ))
    })
}

/// The swtpm records in a VM's run directory. Only a missing directory is
/// empty: anything that cannot be listed is an error, never "no TPM".
fn tpm_records(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        r => r?,
    };
    let mut out = Vec::new();
    for e in entries {
        let e = e?;
        let n = e.file_name();
        let n = n.to_string_lossy();
        if n.starts_with("swtpm.") && n.ends_with(".pid") {
            out.push(e.path());
        }
    }
    Ok(out)
}

/// End the swtpm a record names: TERM, then KILL. The record is removed only
/// once that swtpm is gone; otherwise it stays and this is an error.
async fn end_record(record: &Path, tpm_dir: &Path) -> Result<()> {
    let Some(pid) = record_pid(record)? else {
        return Ok(());
    };
    // Its identity first, so what is recognized is what is signalled.
    let swtpm = ProcId::of(pid);
    for (sig, polls) in [(Signal::Term, 20), (Signal::Kill, 10)] {
        let Some(swtpm) = &swtpm else { break };
        if swtpm_state(pid, record, tpm_dir) != Tpm::Ours {
            break;
        }
        swtpm.signal(sig);
        for _ in 0..polls {
            if swtpm_state(pid, record, tpm_dir) != Tpm::Ours {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    if swtpm_state(pid, record, tpm_dir) == Tpm::Gone {
        let _ = std::fs::remove_file(record);
        return Ok(());
    }
    Err(VmmError::other(format!(
        "the TPM of '{}' (swtpm {pid}) did not exit",
        tpm_dir
            .parent()
            .and_then(Path::file_name)
            .unwrap_or_default()
            .to_string_lossy()
    )))
}

struct PastaLaunch {
    pid: u32,
    root: PathBuf,
    dir: PathBuf,
    tree_key: String,
    starttime: Option<u64>,
}

/// Ends the QEMU (and the TPM record) a start launched when the start does
/// not finish, keeping the VM locked until that has run. `launch_once` calls
/// [`Self::teardown`] synchronously on error exits before returning so retries
/// never overlap with a background task; `Drop` handles cancellation (future
/// dropped mid-await) and panics. The launch shell itself is covered by
/// `complete_or_undo`; this covers the time from the reported pid until the
/// start succeeds. It ends only the pid and record it was handed.
struct LaunchGuard {
    armed: bool,
    /// The launched process, once known.
    process: Option<ProcId>,
    /// Context when `process` is a `pasta` wrapper around QEMU.
    pasta: Option<PastaLaunch>,
    /// The swtpm record and TPM directory of this launch.
    tpm: Option<(PathBuf, PathBuf)>,
    /// The VM's lock, kept until the clean-up has run.
    owner: Option<Owner>,
}

/// TERM, then KILL, a QEMU nobody will use.
async fn end_launched(vm: &ProcId) {
    vm.signal(Signal::Term);
    for _ in 0..20 {
        if vm.liveness() == Liveness::Gone {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    vm.signal(Signal::Kill);
}

impl LaunchGuard {
    fn new() -> Self {
        Self {
            armed: true,
            process: None,
            pasta: None,
            tpm: None,
            owner: None,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    /// Synchronously tears down everything this launch started and disarms the
    /// guard so `Drop` spawns no background task that could race with a retry
    /// in the same directory (e.g. `launch_admitted` falling back to TCG on
    /// `kvm_stalled`). Fields stay armed across each `.await` so dropping the
    /// future mid-teardown still hands remaining cleanup to `Drop`.
    async fn teardown(&mut self, st: &mut QemuState) {
        if !self.armed {
            return;
        }
        if let Some(pasta) = self.pasta.as_ref() {
            let p = pasta.pid;
            let gone = crate::pasta::stop_launched_qemu(
                p,
                pasta.starttime,
                &pasta.root,
                &pasta.dir,
                &pasta.tree_key,
                true,
            )
            .await;
            // Even if `record_pid` had failed to write `pasta.pid`, we own
            // this failed attempt synchronously so ensure shared helpers
            // are stopped before any retry starts.
            #[cfg(unix)]
            crate::nsfwd::stop(&pasta.dir);
            let _ = crate::tree::leave(&pasta.tree_key);
            if gone {
                if st.pasta_pid == Some(p) {
                    st.pasta_pid = None;
                }
                st.netns = false;
            } else {
                tracing::warn!(
                    sandbox = %st.name,
                    "pasta helper did not exit or could not be verified"
                );
            }
            if let Some(vm) = st.process_id.clone() {
                if vm.pid == p {
                    st.set_process(None);
                } else {
                    end_launched(&vm).await;
                    if QemuRuntime::wait_exit(&vm, Duration::from_secs(5)).await {
                        st.set_process(None);
                    }
                }
            }
            self.process = None;
            self.pasta = None;
        } else if let Some(vm) = self.process.as_ref() {
            end_launched(vm).await;
            if QemuRuntime::wait_exit(vm, Duration::from_secs(5)).await
                && st.process_id.as_ref() == Some(vm)
            {
                st.set_process(None);
            }
            self.process = None;
        }
        if let Some((r, d)) = self.tpm.as_ref() {
            let _ = end_record(r, d).await;
            self.tpm = None;
        }
        self.disarm();
        self.owner = None;
    }
}

/// Removes a new VM's directory when dropped armed (its create failed or
/// was dropped before the state file was written).
struct DirGuard(Option<PathBuf>);

impl Drop for DirGuard {
    fn drop(&mut self) {
        if let Some(d) = self.0.take() {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

impl Drop for LaunchGuard {
    fn drop(&mut self) {
        if !self.armed || (self.process.is_none() && self.pasta.is_none() && self.tpm.is_none()) {
            return;
        }
        let (process, pasta, tpm, owner) = (
            self.process.take(),
            self.pasta.take(),
            self.tpm.take(),
            self.owner.take(),
        );
        crate::cleanup::spawn(async move {
            let _owner = owner;
            if let Some(pasta) = pasta {
                let _ = crate::pasta::stop_launched_qemu(
                    pasta.pid,
                    pasta.starttime,
                    &pasta.root,
                    &pasta.dir,
                    &pasta.tree_key,
                    true,
                )
                .await;
            } else if let Some(vm) = process {
                end_launched(&vm).await;
            }
            if let Some((r, d)) = tpm {
                let _ = end_record(&r, &d).await;
            }
        });
    }
}

#[cfg(all(test, unix))]
mod launch_guard_tests {
    use super::*;

    #[tokio::test]
    async fn a_dropped_start_ends_the_qemu_it_launched() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut g = LaunchGuard::new();
        g.process = ProcId::of(pid);
        drop(g);
        assert!(crate::cleanup::settle(Duration::from_secs(10)).await);
        // Reaped by the test: the signal reached it.
        let st = child.wait().unwrap();
        assert!(!st.success());
    }

    #[tokio::test]
    async fn a_finished_start_leaves_the_qemu_alone() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let mut g = LaunchGuard::new();
        g.process = ProcId::of(child.id());
        g.disarm();
        drop(g);
        // The pending list is process-wide: other tests' guards may still be
        // finishing, so give them the same budget the other guard test does.
        assert!(crate::cleanup::settle(Duration::from_secs(10)).await);
        assert!(child.try_wait().unwrap().is_none());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[tokio::test]
    async fn a_dropped_pasta_guard_never_signals_an_unrelated_process() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("vmm/qemu");
        let dir = root.join("vm1");
        std::fs::create_dir_all(&dir).unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        let starttime = crate::pasta::record_pid(&dir, pid);
        let mut g = LaunchGuard::new();
        g.process = ProcId::of(pid);
        g.pasta = Some(PastaLaunch {
            pid,
            root,
            dir: dir.clone(),
            tree_key: "qemu:vm1".into(),
            starttime,
        });
        drop(g);
        assert!(crate::cleanup::settle(Duration::from_secs(10)).await);
        assert!(child.try_wait().unwrap().is_none());
        assert_eq!(crate::pasta::read_pid(&dir), None);
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[tokio::test]
    async fn a_late_pasta_guard_leaves_a_replacement_record_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("vmm/qemu");
        let dir = root.join("vm1");
        std::fs::create_dir_all(&dir).unwrap();
        let mut old = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let mut new = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let new_pid = new.id();
        std::fs::write(dir.join(crate::pasta::PID_FILE), format!("{new_pid} 777\n")).unwrap();
        let mut g = LaunchGuard::new();
        g.process = ProcId::of(old.id());
        g.pasta = Some(PastaLaunch {
            pid: old.id(),
            root,
            dir: dir.clone(),
            tree_key: "qemu:vm1".into(),
            starttime: Some(111),
        });
        drop(g);
        assert!(crate::cleanup::settle(Duration::from_secs(10)).await);
        assert_eq!(crate::pasta::read_pid(&dir), Some((new_pid, Some(777))));
        assert!(old.try_wait().unwrap().is_none());
        assert!(new.try_wait().unwrap().is_none());
        old.kill().unwrap();
        old.wait().unwrap();
        new.kill().unwrap();
        new.wait().unwrap();
    }

    #[tokio::test]
    async fn teardown_stops_process_synchronously_and_disarms_guard() {
        let mut child = tokio::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        // Reap the child as soon as it exits so `pid_alive` does not see a zombie
        // (matching detached launches in `launch_once`).
        let exited = tokio::spawn(async move { child.wait().await });
        let mut st: QemuState = serde_json::from_value(serde_json::json!({
            "name":"vm1", "kind":"instance", "arch":"aarch64", "os":"linux",
            "disk":"/nonexistent/disk", "disk_format":"qcow2", "firmware":{"type":"bios"},
            "cpus":1, "memory_mb":512, "created_at":0,
            "pid":pid, "process_id":ProcId::of(pid)
        }))
        .unwrap();
        let mut g = LaunchGuard::new();
        g.process = ProcId::of(pid);
        g.teardown(&mut st).await;
        assert!(!g.armed);
        assert!(g.process.is_none());
        let exit = exited.await.unwrap().unwrap();
        assert!(!exit.success());
        assert_eq!(st.pid, None);
        drop(g);
    }

    #[tokio::test]
    async fn teardown_disarms_pasta_guard_so_drop_does_not_race_with_retry() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("vmm/qemu");
        let dir = root.join("vm1");
        std::fs::create_dir_all(&dir).unwrap();
        let runtime = QemuRuntime::new(QemuConfig {
            root: root.clone(),
            ..Default::default()
        });
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        let starttime = crate::pasta::record_pid(&dir, pid);
        let mut st: QemuState = serde_json::from_value(serde_json::json!({
            "name":"vm1", "kind":"instance", "arch":"aarch64", "os":"linux",
            "disk":dir.join("disk"), "disk_format":"qcow2", "firmware":{"type":"bios"},
            "cpus":1, "memory_mb":512, "created_at":0,
            "pid":pid, "process_id":ProcId::of(pid), "pasta_pid":pid, "netns":true
        }))
        .unwrap();
        let mut g = LaunchGuard::new();
        g.process = ProcId::of(pid);
        g.owner = Some(runtime.own("vm1").await);
        g.pasta = Some(PastaLaunch {
            pid,
            root,
            dir: dir.clone(),
            tree_key: "qemu:vm1".into(),
            starttime,
        });
        g.teardown(&mut st).await;
        assert!(!g.armed);
        assert!(g.process.is_none());
        assert!(g.pasta.is_none());
        assert!(g.owner.is_none());
        assert_eq!(st.pid, None);
        assert_eq!(st.pasta_pid, None);
        assert!(!st.netns);
        assert_eq!(crate::pasta::read_pid(&dir), None);
        // Simulate a retry taking ownership immediately and even reusing the
        // exact same `(pid, starttime)` record before `g` is dropped: because
        // `teardown` disarmed `g`, `Drop` must not spawn a racing cleanup.
        let _next_owner = tokio::time::timeout(Duration::from_secs(1), runtime.own("vm1"))
            .await
            .expect("teardown released the VM lock");
        let _ = crate::pasta::record_pid(&dir, pid);
        let expected = crate::pasta::read_pid(&dir);
        drop(g);
        assert!(crate::cleanup::settle(Duration::from_secs(10)).await);
        assert_eq!(crate::pasta::read_pid(&dir), expected);
        child.kill().unwrap();
        child.wait().unwrap();
    }
}

/// Whether `st`'s network goes through the Cua network gateway: on macOS
/// and Windows, under Secure Spaces, unless the VM has no network. Without
/// the experiment QEMU's own user network carries it as it always did.
fn gateway_mode(st: &QemuState) -> bool {
    host::HostOs::current() != host::HostOs::Linux
        && !st.restrict_network
        && crate::network::Mode::from_env() == crate::network::Mode::Secure
}

/// The rules a VM's network gateway enforces (macOS, Windows): its
/// settings compiled with [`gateway_context`] under the secure default,
/// else its old policy alone.
fn gateway_rules(st: &QemuState) -> Result<(crate::egress::Rules, crate::egress::Domains)> {
    crate::network::vm_rules_named(
        st.network.as_ref(),
        st.egress.as_ref(),
        st.restrict_network,
        &gateway_context(),
    )
    .map_err(VmmError::from)
}

/// What a VM's gateway knows: the guest's resolver ([`GATEWAY_DNS_IP`])
/// is open on 53; the host is the gateway's address ([`GATEWAY_IP`]),
/// opened only by the localhost preset's ports; the host's own addresses
/// and the daemon's ports stay closed.
fn gateway_context() -> crate::network::NetworkContext {
    let ip = |s: &str| -> std::net::IpAddr { s.parse().expect("a valid address") };
    crate::network::NetworkContext {
        resolvers: vec![ip(GATEWAY_DNS_IP)],
        host_aliases: vec![ip(GATEWAY_IP)],
        host_addrs: crate::network::host_addresses(),
        // The tree range: the gateway carries it to the tree's running
        // members only ([`crate::tree`]).
        tree: crate::tree::context_tree(),
        other_trees: vec![],
        daemon_ports: crate::network::daemon_ports(),
    }
}

/// The guest's network behind the Cua network gateway: QEMU's user-network
/// layout, so a guest (or a snapshot of one) made under either works under
/// the other.
const GATEWAY_SUBNET: &str = "10.0.2.0/24";
const GATEWAY_IP: &str = "10.0.2.2";
const GATEWAY_DNS_IP: &str = "10.0.2.3";
const GATEWAY_MAC: &str = "5a:94:ef:e4:0c:dd";

/// A short folder for the gateway's Unix sockets of the VM in `dir`.
fn gateway_run_dir(dir: &Path) -> PathBuf {
    use sha2::{Digest, Sha256};
    let h = Sha256::digest(dir.to_string_lossy().as_bytes());
    std::env::temp_dir().join(format!("cuagw-{}", hex12(&h)))
}

fn hex12(b: &[u8]) -> String {
    b.iter().take(6).map(|x| format!("{x:02x}")).collect()
}

/// Ends a gateway whose QEMU never started (it would end by itself after
/// two minutes).
struct GatewayGuard(Option<ProcId>);

impl Drop for GatewayGuard {
    fn drop(&mut self) {
        if let Some(gateway) = self.0.take() {
            gateway.signal(Signal::Term);
        }
    }
}
