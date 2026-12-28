//! VM density on one host: what running VMs really use, and whether one
//! more fits.
//!
//! A VM's guest RAM is reserved (`memory_mb`) but used lazily, and VMs
//! restored from one memory snapshot (golden warm starts, forks of a
//! checkpoint) map its RAM file copy-on-write: the pages none of them wrote
//! are one copy in the host page cache. So reservations overstate what a
//! host of such VMs uses, often several times over, and admission counts
//! what is actually resident instead:
//!
//! * each VM's **private** memory: its process's own pages (macOS
//!   `phys_footprint`, which leaves out clean file-backed pages; Linux
//!   `RssAnon` + `VmSwap`): its guest's writes and QEMU's own memory. On
//!   Windows it is the process's commit charge, which also holds memory it
//!   has allocated and not touched yet (see [`VmUse::private_mb`]);
//! * each **shared RAM file** a running VM maps, counted once: the part of
//!   it that is resident (`mincore`);
//! * the host's own **available** physical memory (on every OS; never page
//!   file or commit headroom) and **pressure**, so other programs on the
//!   machine count too.
//!
//! A new VM is admitted when, with what it is expected to need (the median
//! private memory of the running VMs it most resembles), VMs stay under
//! [`DensityConfig::max_rss_fraction`] of the host's memory, the host keeps
//! [`DensityConfig::min_available_mb`] available, and the vCPUs of all VMs
//! stay within [`DensityConfig::vcpu_overcommit`] times the host's CPUs.
//! Rollout VMs mostly wait (on a trainer, a model, the network), so vCPUs
//! are overcommitted several times by default; memory is not overcommitted
//! beyond what is measured.
//!
//! A VM that was admitted but whose launch has not finished (it is booting,
//! or its RAM is still arriving from a snapshot stream) is **pending**: it
//! counts as at least what it is expected to end up using, so a burst of
//! creates cannot all be admitted against memory none of them holds yet. It
//! stops being pending the moment its launch finishes ([`Pending`]), is
//! deleted or fails, and from then on only what it really holds counts.
//! What a new VM is expected to need comes from VMs that have finished
//! launching (a VM halfway through its boot would make the estimate too
//! small), else its guest RAM.
//!
//! Sums never wrap: one that does not fit its type counts as more than any
//! limit, so an absurd request is refused, not admitted.
//!
//! [`decide`] is pure (unit tested); [`measure`], [`host_memory`] and
//! [`file_resident_mb`] read the OS.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Default share of the host's physical memory running VMs may use.
pub const DEFAULT_MAX_RSS_FRACTION: f64 = 0.8;
/// Default vCPUs per host CPU.
pub const DEFAULT_VCPU_OVERCOMMIT: f64 = 8.0;
/// How long an admitted VM counts as at least its estimate (its memory
/// grows while it restores or boots).
pub const SETTLE: Duration = Duration::from_secs(45);

/// Admission limits for VMs on this host.
#[derive(Clone, Debug, PartialEq)]
pub struct DensityConfig {
    /// The share of physical memory (0..=1) running VMs may use, counting
    /// shared snapshot pages once (`CUA_VM_MAX_RSS_FRACTION`).
    pub max_rss_fraction: f64,
    /// vCPUs per host CPU (at least 1; `CUA_VM_VCPU_OVERCOMMIT`).
    pub vcpu_overcommit: f64,
    /// Memory the host keeps available for everything else, in MiB
    /// (`CUA_VM_MIN_AVAILABLE_MB`; default an eighth of physical memory,
    /// between 1 and 8 GiB).
    pub min_available_mb: u64,
    /// Off: no admission check (`CUA_VM_ADMISSION=0`).
    pub enabled: bool,
}

impl Default for DensityConfig {
    fn default() -> Self {
        Self {
            max_rss_fraction: DEFAULT_MAX_RSS_FRACTION,
            vcpu_overcommit: DEFAULT_VCPU_OVERCOMMIT,
            min_available_mb: 0,
            enabled: true,
        }
    }
}

impl DensityConfig {
    /// The defaults with the `CUA_VM_*` environment applied; invalid values
    /// are ignored with a warning.
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// [`Self::from_env`] over any lookup (tests).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let mut c = Self::default();
        let num = |k: &str| -> Option<f64> {
            let v = get(k)?;
            match v.trim().parse::<f64>() {
                Ok(f) if f.is_finite() => Some(f),
                _ => {
                    tracing::warn!(key = k, value = v, "ignoring a non-numeric setting");
                    None
                }
            }
        };
        if let Some(f) = num("CUA_VM_MAX_RSS_FRACTION") {
            if f > 0.0 && f <= 1.0 {
                c.max_rss_fraction = f;
            } else {
                tracing::warn!(
                    value = f,
                    "CUA_VM_MAX_RSS_FRACTION must be in (0, 1]; ignored"
                );
            }
        }
        if let Some(f) = num("CUA_VM_VCPU_OVERCOMMIT") {
            if f >= 1.0 {
                c.vcpu_overcommit = f;
            } else {
                tracing::warn!(
                    value = f,
                    "CUA_VM_VCPU_OVERCOMMIT must be at least 1; ignored"
                );
            }
        }
        if let Some(f) = num("CUA_VM_MIN_AVAILABLE_MB")
            && f >= 0.0
        {
            c.min_available_mb = f as u64;
        }
        if let Some(v) = get("CUA_VM_ADMISSION") {
            c.enabled = !matches!(v.trim(), "0" | "off" | "false" | "no");
        }
        c
    }

    /// The available-memory floor for a host of `total_mb`.
    pub fn floor_mb(&self, total_mb: u64) -> u64 {
        if self.min_available_mb > 0 {
            self.min_available_mb
        } else {
            (total_mb / 8).clamp(1024, 8192)
        }
    }

    /// Most vCPUs all VMs may have on a host of `host_cpus` CPUs.
    pub fn vcpu_limit(&self, host_cpus: u32) -> u32 {
        (f64::from(host_cpus) * self.vcpu_overcommit).floor() as u32
    }

    /// Most memory (MiB) running VMs may use on a host of `total_mb`.
    pub fn rss_cap_mb(&self, total_mb: u64) -> u64 {
        (total_mb as f64 * self.max_rss_fraction) as u64
    }
}

pub use cua_home::memory::{HostMemory, Pressure, host_memory, linux_pressure};

/// One running VM as measured.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VmUse {
    pub name: String,
    pub vcpus: u32,
    /// Its configured guest RAM (MiB).
    pub memory_mb: u64,
    /// The memory charged to it alone (MiB), shared snapshot pages excluded,
    /// counted against the VM memory limit: what it has written, in RAM,
    /// compressed or swapped out (macOS, Linux). Windows has no such counter:
    /// there it is the commit charge, an upper bound that also holds memory
    /// allocated and never touched. (The working set is no substitute: it
    /// drops pages Windows trimmed to the page file.)
    pub private_mb: u64,
    /// The part of `private_mb` that the host's available memory already
    /// reflects (MiB). All of it on macOS and Linux; on Windows only what is
    /// in RAM, as `ullAvailPhys` falls when a page is touched, not when it is
    /// committed.
    pub in_ram_mb: u64,
    /// The snapshot RAM file it maps copy-on-write, if any.
    pub shared_file: Option<PathBuf>,
}

/// Everything admission looks at.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Usage {
    pub vms: Vec<VmUse>,
    /// Resident pages of each distinct shared RAM file in use (MiB).
    pub shared: Vec<(PathBuf, u64)>,
    /// `None` when the OS does not say.
    pub host: Option<HostMemory>,
    /// Logical CPUs.
    pub host_cpus: u32,
    /// The most VMs the hypervisor runs at once on this host, and how many
    /// it runs now, of any program (macOS: `kern.hv.max_address_spaces`,
    /// 128, every QEMU and Apple Virtualization VM counted). `None`: no
    /// such limit known.
    pub hypervisor: Option<HypervisorSlots>,
}

/// The hypervisor's VM slots (macOS Hypervisor.framework address spaces).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HypervisorSlots {
    pub max: u32,
    pub used: u32,
}

impl Usage {
    /// Shared snapshot memory, each file once (MiB).
    pub fn shared_mb(&self) -> u64 {
        sum_mb(self.shared.iter().map(|(_, mb)| *mb))
    }
    /// What the running VMs use together (MiB).
    pub fn vm_rss_mb(&self) -> u64 {
        sum_mb(self.vms.iter().map(|v| v.private_mb)).saturating_add(self.shared_mb())
    }
    /// vCPUs of the running VMs.
    pub fn vcpus(&self) -> u64 {
        self.vms.iter().map(|v| u64::from(v.vcpus)).sum()
    }
}

/// Adds up MiB, stopping at `u64::MAX`.
fn sum_mb(mb: impl Iterator<Item = u64>) -> u64 {
    mb.fold(0, u64::saturating_add)
}

/// Whether `a + b` is more than `limit`. A sum too big for `u64` is.
fn exceeds(a: u64, b: u64, limit: u64) -> bool {
    a.checked_add(b).is_none_or(|sum| sum > limit)
}

/// A VM about to start.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Request {
    pub name: String,
    pub vcpus: u32,
    pub memory_mb: u64,
    /// The snapshot RAM file it will map copy-on-write.
    pub shared_file: Option<PathBuf>,
    /// The size of that file (MiB), counted when no running VM maps it yet.
    pub shared_file_mb: u64,
}

/// A VM admitted whose launch has not finished (booting, or restoring a
/// snapshot): its memory is still arriving. It counts as at least
/// `expected_mb` until its launch finishes, it is deleted or fails, or
/// [`SETTLE`] has passed (a launch that never ends must not hold memory for
/// ever).
#[derive(Clone, Debug)]
pub struct Pending {
    pub name: String,
    pub vcpus: u32,
    pub expected_mb: u64,
    pub at: Instant,
    /// The snapshot RAM file it maps copy-on-write, if any, and its size
    /// (MiB): counted once for all pending VMs of that file, until a
    /// running VM's measurement shows it.
    pub shared_file: Option<PathBuf>,
    pub shared_file_mb: u64,
}

/// What [`decide`] says yes with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Admit {
    /// The private memory the new VM is expected to need (MiB).
    pub expected_mb: u64,
}

/// Why a VM does not fit, for people.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal(pub String);

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn median(mut v: Vec<u64>) -> Option<u64> {
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    Some(v[v.len() / 2])
}

fn gib(mb: u64) -> String {
    format!("{:.1} GiB", mb as f64 / 1024.0)
}

/// The private memory `req` is expected to need: the median of the settled
/// VMs mapping the same snapshot, else of those of its size, else its whole
/// guest RAM; never more than its RAM (plus QEMU's own ~10%), never under
/// 64 MiB. VMs in `pending` are not settled: they are mid-boot or
/// mid-restore, small now and bigger later, so they say nothing about what
/// a VM ends up using.
pub fn estimate_mb(usage: &Usage, pending: &[Pending], req: &Request) -> u64 {
    let like = |f: &dyn Fn(&VmUse) -> bool| {
        median(
            usage
                .vms
                .iter()
                .filter(|v| !pending.iter().any(|p| p.name == v.name) && f(v))
                .map(|v| v.private_mb)
                .collect(),
        )
    };
    let est = req
        .shared_file
        .as_ref()
        .and_then(|f| like(&|v: &VmUse| v.shared_file.as_ref() == Some(f)))
        .or_else(|| like(&|v: &VmUse| v.memory_mb == req.memory_mb))
        .unwrap_or(req.memory_mb);
    est.clamp(64, vm_ceiling_mb(req.memory_mb))
}

/// The most one VM of `memory_mb` guest RAM can hold: its RAM plus QEMU's
/// own (~10% and 64 MiB).
fn vm_ceiling_mb(memory_mb: u64) -> u64 {
    memory_mb.saturating_add(memory_mb / 10).saturating_add(64)
}

/// What pending VMs hold that `usage` does not show yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PendingTotals {
    /// Private memory still to arrive (MiB): for a pending VM that is
    /// measured, what it is expected to end at less what it has; for one
    /// that is not (its process has not started), all of it. Plus the
    /// part of each shared RAM file only pending VMs map that is not
    /// resident yet, once per file.
    pub mb: u64,
    /// What they will still take from the host's available memory (MiB): as
    /// `mb`, but for a measured VM less only what it has in RAM
    /// ([`VmUse::in_ram_mb`]). The same as `mb` on macOS and Linux.
    pub from_available_mb: u64,
    /// vCPUs of the pending VMs that are not measured yet.
    pub vcpus: u64,
    /// Pending VMs whose process does not exist yet.
    pub launching: u64,
}

/// Sums what `pending` VMs add on top of `usage`. A pending VM and its
/// measurement count once (the larger of the two), and a shared RAM file
/// counts once however many VMs map it, pending or running.
pub fn pending_totals(usage: &Usage, pending: &[Pending]) -> PendingTotals {
    let mut t = PendingTotals::default();
    let mut files: Vec<(&Path, u64)> = vec![];
    let mut add = |mb: u64, from_available_mb: u64| {
        t.mb = t.mb.saturating_add(mb);
        t.from_available_mb = t.from_available_mb.saturating_add(from_available_mb);
    };
    for p in pending {
        match usage.vms.iter().find(|v| v.name == p.name) {
            Some(v) => add(
                p.expected_mb.saturating_sub(v.private_mb),
                p.expected_mb.saturating_sub(v.in_ram_mb),
            ),
            None => {
                add(p.expected_mb, p.expected_mb);
                t.vcpus += u64::from(p.vcpus);
                t.launching += 1;
            }
        }
        if let Some(f) = &p.shared_file
            && !files.iter().any(|(g, _)| *g == f.as_path())
        {
            files.push((f, p.shared_file_mb));
        }
    }
    for (f, size) in files {
        let resident = usage
            .shared
            .iter()
            .find(|(g, _)| g == f)
            .map_or(0, |(_, mb)| *mb);
        let rest = size.saturating_sub(resident);
        add(rest, rest);
    }
    t
}

/// Whether `req` may start now. `pending` are VMs admitted whose launch has
/// not finished (each counts as at least its estimate; those already
/// measured in `usage` count as the larger of the two).
pub fn decide(
    cfg: &DensityConfig,
    usage: &Usage,
    pending: &[Pending],
    req: &Request,
) -> Result<Admit, Refusal> {
    decide_inner(cfg, usage, pending, req).map_err(|r| {
        // A VM that never fits (bigger than everything VMs may use) is not
        // held back by the others: nothing to stop.
        if r.0.contains(NEVER_FITS) {
            r
        } else {
            Refusal(format!("{} {}", r.0, holders_note(usage, pending, req)))
        }
    })
}

/// Marks a refusal of a VM bigger than the host's whole VM memory limit.
const NEVER_FITS: &str = "more than this host's VM memory limit";

/// Opens the sentence that names the VMs holding this host's capacity; its
/// presence is how a refusal is told from one where none of this runtime's
/// VMs is running ([`HOLDERS_NONE`]).
pub const HOLDERS_RUNNING: &str = "Running now:";
/// Said when no VM of this runtime runs: the host's capacity is held by
/// other programs, or the limits are set too tight for this machine.
pub const HOLDERS_NONE: &str = "No Cua VM is running";

/// What to stop or free, for a refusal: the VMs holding capacity, biggest
/// first, or that none is.
pub fn holders_note(usage: &Usage, pending: &[Pending], req: &Request) -> String {
    let mut vms: Vec<(&str, u64, u32)> = usage
        .vms
        .iter()
        .filter(|v| v.name != req.name)
        .map(|v| {
            let held = pending
                .iter()
                .find(|p| p.name == v.name)
                .map_or(v.private_mb, |p| p.expected_mb.max(v.private_mb));
            (v.name.as_str(), held, v.vcpus)
        })
        .collect();
    for p in pending {
        if p.name != req.name && !vms.iter().any(|(n, _, _)| *n == p.name) {
            vms.push((p.name.as_str(), p.expected_mb, p.vcpus));
        }
    }
    if vms.is_empty() {
        return format!(
            "{HOLDERS_NONE} on this machine, so other programs are using its memory or CPUs: close some, or raise the limits (CUA_VM_MAX_RSS_FRACTION, CUA_VM_MIN_AVAILABLE_MB)."
        );
    }
    vms.sort_by_key(|(_, mb, _)| std::cmp::Reverse(*mb));
    let shown: Vec<String> = vms
        .iter()
        .take(5)
        .map(|(n, mb, c)| format!("{n} ({}, {c} vCPUs)", gib(*mb)))
        .collect();
    let more = vms.len().saturating_sub(5);
    format!(
        "{HOLDERS_RUNNING} {}{}. Stop or delete the ones you do not need; `cua sb list` shows them.",
        shown.join(", "),
        if more > 0 {
            format!(" and {more} more")
        } else {
            String::new()
        }
    )
}

fn decide_inner(
    cfg: &DensityConfig,
    usage: &Usage,
    pending: &[Pending],
    req: &Request,
) -> Result<Admit, Refusal> {
    // A shared RAM file already counted (mapped by a running VM, or reserved
    // by a pending one) costs nothing more.
    let new_shared = match &req.shared_file {
        Some(f)
            if !usage.shared.iter().any(|(p, _)| p == f)
                && !pending.iter().any(|p| p.shared_file.as_ref() == Some(f)) =>
        {
            req.shared_file_mb
        }
        _ => 0,
    };
    let expected = fork_private_mb(estimate_mb(usage, pending, req), new_shared, req);
    if !cfg.enabled {
        return Ok(Admit {
            expected_mb: expected,
        });
    }
    // Pending VMs: whatever their measurement does not show yet.
    let totals = pending_totals(usage, pending);
    let need = expected.saturating_add(new_shared);

    if let Some(hv) = usage.hypervisor {
        // VMs admitted but not yet launched hold no address space yet.
        let used = u64::from(hv.used) + totals.launching;
        if used >= u64::from(hv.max) {
            return Err(Refusal(format!(
                "this host's hypervisor runs at most {} VMs at once and {} run or are starting \
                 (every QEMU and Apple Virtualization VM on the machine counts; macOS \
                 kern.hv.max_address_spaces), so '{}' does not fit; delete a VM or create it \
                 on another machine (on=\"auto\")",
                hv.max, used, req.name
            )));
        }
    }
    let limit = cfg.vcpu_limit(usage.host_cpus.max(1));
    let vcpus = usage.vcpus() + totals.vcpus;
    if exceeds(vcpus, u64::from(req.vcpus), u64::from(limit)) {
        return Err(Refusal(format!(
            "this host is at its VM CPU limit: its VMs have {vcpus} vCPUs on {} CPUs \
             (vcpu_overcommit {}x allows {limit}), so '{}' with {} more does not fit; \
             delete a Space, give it fewer CPUs, raise CUA_VM_VCPU_OVERCOMMIT, or create \
             it on another machine (on=\"auto\")",
            usage.host_cpus, cfg.vcpu_overcommit, req.name, req.vcpus
        )));
    }
    let Some(host) = usage.host else {
        // The OS does not say how much memory there is: CPUs only.
        return Ok(Admit {
            expected_mb: expected,
        });
    };
    if host.pressure == Pressure::Critical {
        return Err(Refusal(format!(
            "this host's memory pressure is critical ({} available of {}), so '{}' was not \
             started; delete a Space or create it on another machine (on=\"auto\")",
            gib(host.available_mb),
            gib(host.total_mb),
            req.name
        )));
    }
    let cap = cfg.rss_cap_mb(host.total_mb);
    // One VM bigger than everything VMs may use here never fits, however
    // many VMs are deleted: say what it asked for and the cap.
    if need > cap {
        return Err(Refusal(format!(
            "'{}' needs about {} of memory ({} asked), more than this host's VM memory \
             limit of {} (max_rss_fraction {} of {}); give it less memory (--memory), \
             raise CUA_VM_MAX_RSS_FRACTION on this host, or create it on a machine with \
             more memory (on=\"auto\")",
            req.name,
            gib(need),
            gib(req.memory_mb),
            gib(cap),
            cfg.max_rss_fraction,
            gib(host.total_mb)
        )));
    }
    let used = usage.vm_rss_mb().saturating_add(totals.mb);
    if exceeds(used, need, cap) {
        return Err(Refusal(format!(
            "this host is at its VM memory limit: its VMs use {} (shared snapshot pages \
             counted once) of the {} they may use (max_rss_fraction {} of {}), and '{}' \
             is expected to need {} more; delete a Space, give it less memory, raise \
             CUA_VM_MAX_RSS_FRACTION, or create it on another machine (on=\"auto\")",
            gib(used),
            gib(cap),
            cfg.max_rss_fraction,
            gib(host.total_mb),
            req.name,
            gib(need)
        )));
    }
    let floor = cfg.floor_mb(host.total_mb);
    let avail = host.available_mb.saturating_sub(totals.from_available_mb);
    if exceeds(need, floor, avail) {
        return Err(Refusal(format!(
            "this host has {} of memory available and keeps {} free for everything else, \
             so '{}', expected to need {}, does not fit; delete a Space, close programs, \
             or create it on another machine (on=\"auto\")",
            gib(avail),
            gib(floor),
            req.name,
            gib(need)
        )));
    }
    Ok(Admit {
        expected_mb: expected,
    })
}

/// The private memory a VM is expected to need when it also brings a shared
/// RAM file nobody maps yet (`new_shared_mb`, the first fork of a checkpoint
/// or the first restore of a snapshot): each of its guest pages is either
/// still the file's page or its own private copy, never both, so together
/// they are at most its guest RAM plus QEMU's own (the same bound
/// [`estimate_mb`] applies). Charging the full guest RAM as private on top
/// of the whole file counted one VM's memory twice. Later VMs of the same
/// file still get the full estimate until a sibling has settled, so a burst
/// of forks is charged its honest worst case.
fn fork_private_mb(estimate: u64, new_shared_mb: u64, req: &Request) -> u64 {
    if new_shared_mb == 0 {
        return estimate;
    }
    estimate
        .min(vm_ceiling_mb(req.memory_mb).saturating_sub(new_shared_mb))
        .max(64)
}

/// How much more VM memory (MiB) this host takes now: the least of what
/// the cap and the available-memory floor leave.
pub fn headroom_mb(cfg: &DensityConfig, usage: &Usage, pending: &[Pending]) -> Option<u64> {
    let host = usage.host?;
    let totals = pending_totals(usage, pending);
    let by_cap = cfg
        .rss_cap_mb(host.total_mb)
        .saturating_sub(usage.vm_rss_mb())
        .saturating_sub(totals.mb);
    let by_floor = host
        .available_mb
        .saturating_sub(totals.from_available_mb)
        .saturating_sub(cfg.floor_mb(host.total_mb));
    let hv_full = usage
        .hypervisor
        .is_some_and(|h| u64::from(h.used) + totals.launching >= u64::from(h.max));
    Some(if host.pressure == Pressure::Critical || hv_full {
        0
    } else {
        by_cap.min(by_floor)
    })
}

/// The median private memory of the settled running VMs (MiB), what one
/// more is expected to need.
pub fn typical_vm_mb(usage: &Usage, pending: &[Pending]) -> Option<u64> {
    median(
        usage
            .vms
            .iter()
            .filter(|v| !pending.iter().any(|p| p.name == v.name))
            .map(|v| v.private_mb)
            .collect(),
    )
}

/// Logical CPUs of this host.
pub fn host_cpus() -> u32 {
    std::thread::available_parallelism()
        .map(|n| u32::try_from(n.get()).unwrap_or(u32::MAX))
        .unwrap_or(1)
}

/// The memory charged to process `pid` alone (MiB; [`VmUse::private_mb`]), or
/// `None` when it is gone or the OS does not say.
pub fn process_private_mb(pid: u32) -> Option<u64> {
    imp::process_memory(pid).map(|m| m.private >> 20)
}

/// A process's memory, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProcessMemory {
    /// [`VmUse::private_mb`].
    private: u64,
    /// [`VmUse::in_ram_mb`].
    in_ram: u64,
}

impl ProcessMemory {
    /// macOS and Linux: `private` counts pages once they are written, which
    /// is when they leave the host's available memory.
    #[cfg(any(target_os = "macos", target_os = "linux", test))]
    fn touched(private: u64) -> Self {
        Self {
            private,
            in_ram: private,
        }
    }

    /// Windows, from `PrivateUsage` (the commit charge) and `WorkingSetSize`
    /// (its pages in RAM). The working set also holds shared pages (DLLs), so
    /// it can be the bigger one of a small process.
    #[cfg(any(windows, test))]
    fn windows(private_usage: u64, working_set: u64) -> Self {
        Self {
            private: private_usage,
            in_ram: working_set.min(private_usage),
        }
    }
}

/// How much of `path` is in memory (MiB), by `mincore` over a read-only
/// mapping of it.
pub fn file_resident_mb(path: &Path) -> Option<u64> {
    imp::file_resident_bytes(path).map(|b| b >> 20)
}

/// Measures running VMs and the shared files they map: `vms` are
/// `(name, pid, vcpus, memory_mb, shared_file)`; one whose process is gone
/// is left out.
pub fn measure(vms: &[(String, u32, u32, u64, Option<PathBuf>)]) -> Usage {
    let mut out = Usage {
        host: host_memory(),
        host_cpus: host_cpus(),
        hypervisor: imp::hypervisor_slots(),
        ..Default::default()
    };
    for (name, pid, vcpus, memory_mb, shared) in vms {
        let Some(memory) = imp::process_memory(*pid) else {
            continue;
        };
        if let Some(f) = shared
            && !out.shared.iter().any(|(p, _)| p == f)
        {
            out.shared
                .push((f.clone(), file_resident_mb(f).unwrap_or(0)));
        }
        out.vms.push(VmUse {
            name: name.clone(),
            vcpus: *vcpus,
            memory_mb: *memory_mb,
            private_mb: memory.private >> 20,
            in_ram_mb: memory.in_ram >> 20,
            shared_file: shared.clone(),
        });
    }
    out
}

#[cfg(unix)]
mod imp_unix {
    use std::path::Path;

    /// Resident bytes of a file, by `mincore` over a private read-only map.
    pub fn file_resident_bytes(path: &Path) -> Option<u64> {
        use std::os::fd::AsRawFd;
        let f = std::fs::File::open(path).ok()?;
        let len = f.metadata().ok()?.len() as usize;
        if len == 0 {
            return Some(0);
        }
        // SAFETY: sysconf has no preconditions.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as usize;
        // SAFETY: a read-only shared mapping of an open file of `len` bytes;
        // unmapped below on every path.
        let addr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                f.as_raw_fd(),
                0,
            )
        };
        if addr == libc::MAP_FAILED {
            return None;
        }
        let pages = len.div_ceil(page);
        let mut vec = vec![0u8; pages];
        // SAFETY: `addr`/`len` is the mapping above and `vec` has one byte
        // per page of it.
        let r = unsafe { libc::mincore(addr, len, vec.as_mut_ptr().cast()) };
        // SAFETY: the mapping made above.
        unsafe { libc::munmap(addr, len) };
        if r != 0 {
            return None;
        }
        let resident = vec.iter().filter(|b| **b & 1 != 0).count() as u64;
        Some(resident * page as u64)
    }
}

#[cfg(target_os = "macos")]
mod imp {
    pub use super::imp_unix::file_resident_bytes;

    /// `phys_footprint`: dirty private and compressed pages, IOKit and
    /// Hypervisor.framework memory; clean file-backed pages (a snapshot
    /// RAM file's unwritten pages) are not in it.
    pub fn process_memory(pid: u32) -> Option<super::ProcessMemory> {
        // SAFETY: a zeroed out struct of the V4 flavor, which proc_pid_rusage
        // fills.
        let mut ri: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
        // SAFETY: `ri` is a valid rusage_info_v4 for RUSAGE_INFO_V4.
        let r = unsafe {
            libc::proc_pid_rusage(
                pid as i32,
                libc::RUSAGE_INFO_V4,
                (&mut ri as *mut libc::rusage_info_v4).cast(),
            )
        };
        (r == 0).then(|| super::ProcessMemory::touched(ri.ri_phys_footprint))
    }

    fn sysctl_u64(name: &std::ffi::CStr) -> Option<u64> {
        let mut v: u64 = 0;
        let mut len = std::mem::size_of::<u64>();
        // SAFETY: a NUL-terminated name and an out buffer of `len` bytes.
        let r = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                (&mut v as *mut u64).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        // 4-byte values land in the low half (little endian).
        (r == 0).then_some(if len == 4 { v & 0xffff_ffff } else { v })
    }

    /// Hypervisor.framework's VM limit and the VMs using it now: every
    /// QEMU (`hvf`) and Apple Virtualization VM process on the machine.
    pub fn hypervisor_slots() -> Option<super::HypervisorSlots> {
        let max = sysctl_u64(c"kern.hv.max_address_spaces")? as u32;
        let mut pids = vec![0i32; 8192];
        // SAFETY: a buffer of `pids.len()` ints and its size in bytes.
        let n = unsafe {
            libc::proc_listallpids(
                pids.as_mut_ptr().cast(),
                (pids.len() * std::mem::size_of::<i32>()) as i32,
            )
        };
        if n <= 0 {
            return None;
        }
        let mut used = 0;
        let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        for pid in &pids[..(n as usize).min(pids.len())] {
            // SAFETY: a buffer of its own size.
            let len =
                unsafe { libc::proc_pidpath(*pid, path.as_mut_ptr().cast(), path.len() as u32) };
            if len <= 0 {
                continue;
            }
            let p = &path[..len as usize];
            let name = p.rsplit(|b| *b == b'/').next().unwrap_or(p);
            if name.starts_with(b"qemu-system-")
                || name == b"com.apple.Virtualization.VirtualMachine"
            {
                used += 1;
            }
        }
        Some(super::HypervisorSlots { max, used })
    }
}

#[cfg(target_os = "linux")]
mod imp {
    pub use super::imp_unix::file_resident_bytes;

    fn kb(text: &str, key: &str) -> Option<u64> {
        let line = text.lines().find(|l| l.starts_with(key))?;
        line.split_whitespace().nth(1)?.parse().ok()
    }

    #[cfg(test)]
    pub fn kb_for_test(text: &str, key: &str) -> Option<u64> {
        kb(text, key)
    }

    /// Anonymous memory (what the guest wrote, including copy-on-write
    /// copies of a snapshot file's pages) and swap.
    ///
    /// Read from `/proc/<pid>/status` (`RssAnon`, `VmSwap`), which the kernel
    /// keeps as counters. `smaps_rollup` gives the same figure but walks the
    /// page tables of the whole guest RAM (about 5 ms for a 4 GiB VM), and
    /// admission measures every running VM for each new one: with hundreds
    /// of VMs that walk made creates serial and quadratic (256 forks: create
    /// p50 31 s, max 133 s). Kernels before 4.5 have no `RssAnon`; they use
    /// `smaps_rollup`.
    pub fn process_memory(pid: u32) -> Option<super::ProcessMemory> {
        private_kb(pid).map(|kb| super::ProcessMemory::touched(kb.saturating_mul(1024)))
    }

    fn private_kb(pid: u32) -> Option<u64> {
        if let Ok(t) = std::fs::read_to_string(format!("/proc/{pid}/status"))
            && let Some(anon) = kb(&t, "RssAnon:")
        {
            return Some(anon.saturating_add(kb(&t, "VmSwap:").unwrap_or(0)));
        }
        let t = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?;
        Some(kb(&t, "Anonymous:")?.saturating_add(kb(&t, "Swap:").unwrap_or(0)))
    }

    /// KVM has no small fixed VM limit.
    pub fn hypervisor_slots() -> Option<super::HypervisorSlots> {
        None
    }
}

/// Windows: a VM process's commit charge and working set
/// (`GetProcessMemoryInfo`), so admission and warm pools can see them.
#[cfg(windows)]
mod imp {
    use std::path::Path;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    pub fn process_memory(pid: u32) -> Option<super::ProcessMemory> {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return None;
            }
            let mut c: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
            c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
            let ok =
                GetProcessMemoryInfo(h, (&mut c as *mut PROCESS_MEMORY_COUNTERS_EX).cast(), c.cb);
            CloseHandle(h);
            (ok != 0).then(|| {
                super::ProcessMemory::windows(c.PrivateUsage as u64, c.WorkingSetSize as u64)
            })
        }
    }

    pub fn file_resident_bytes(_: &Path) -> Option<u64> {
        None
    }

    pub fn hypervisor_slots() -> Option<super::HypervisorSlots> {
        None
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod imp {
    use std::path::Path;
    pub fn process_memory(_: u32) -> Option<super::ProcessMemory> {
        None
    }
    pub fn file_resident_bytes(_: &Path) -> Option<u64> {
        None
    }
    pub fn hypervisor_slots() -> Option<super::HypervisorSlots> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn psi_full_is_critical_only_while_memory_is_scarce() {
        // The CI runner after a build: 6.4 of 7.8 GiB available, full 12%.
        assert_eq!(linux_pressure(12.0, 30.0, 6_550, 7_990), Pressure::Warn);
        assert_eq!(linux_pressure(12.0, 30.0, 700, 7_990), Pressure::Critical);
        assert_eq!(linux_pressure(0.0, 11.0, 6_550, 7_990), Pressure::Warn);
        assert_eq!(linux_pressure(1.0, 2.0, 100, 7_990), Pressure::Normal);
    }

    fn vm(name: &str, private_mb: u64, shared: Option<&str>) -> VmUse {
        VmUse {
            name: name.into(),
            vcpus: 1,
            memory_mb: 1024,
            private_mb,
            in_ram_mb: private_mb,
            shared_file: shared.map(PathBuf::from),
        }
    }

    fn host(total_mb: u64, available_mb: u64) -> Option<HostMemory> {
        Some(HostMemory {
            total_mb,
            available_mb,
            compressed_mb: 0,
            pressure: Pressure::Normal,
        })
    }

    fn req(name: &str, shared: Option<&str>) -> Request {
        Request {
            name: name.into(),
            vcpus: 1,
            memory_mb: 1024,
            shared_file: shared.map(PathBuf::from),
            shared_file_mb: 1024,
        }
    }

    fn cfg() -> DensityConfig {
        DensityConfig {
            max_rss_fraction: 0.5,
            vcpu_overcommit: 4.0,
            min_available_mb: 1024,
            enabled: true,
        }
    }

    /// The CI runner: 7.8 GiB, nothing running, default fraction (6.2 GiB
    /// for VMs).
    fn runner() -> (DensityConfig, Usage) {
        let cfg = DensityConfig {
            min_available_mb: 0,
            ..DensityConfig::default()
        };
        let u = Usage {
            host: host(7_990, 7_200),
            host_cpus: 4,
            ..Default::default()
        };
        (cfg, u)
    }

    fn fresh(name: &str, memory_mb: u64) -> Request {
        Request {
            name: name.into(),
            vcpus: 2,
            memory_mb,
            shared_file: None,
            shared_file_mb: 0,
        }
    }

    #[test]
    fn a_refusal_names_the_vms_holding_the_host() {
        let (cfg, mut u) = runner();
        // Two VMs left running (a failed create's leftover among them) hold
        // the 6.2 GiB VMs may use: the next 4 GiB VM is refused and the
        // message names them, biggest first.
        u.vms = vec![vm("leftover", 3_900, None), vm("mine", 2_000, None)];
        let e = decide(&cfg, &u, &[], &fresh("next", 4096)).unwrap_err().0;
        assert!(e.contains("VM memory limit"), "{e}");
        assert!(e.contains(HOLDERS_RUNNING), "{e}");
        assert!(
            e.find("leftover").unwrap() < e.find("mine").unwrap(),
            "biggest first: {e}"
        );
        assert!(!e.contains(HOLDERS_NONE), "{e}");
    }

    #[test]
    fn a_refusal_with_no_vm_running_says_other_programs_hold_it() {
        let (cfg, mut u) = runner();
        // Nothing of ours runs, yet only 1 GiB of memory is available.
        u.host = host(7_990, 1_000);
        let e = decide(&cfg, &u, &[], &fresh("first", 4096)).unwrap_err().0;
        assert!(e.contains(HOLDERS_NONE), "{e}");
        assert!(!e.contains(HOLDERS_RUNNING), "{e}");
    }

    #[test]
    fn a_vm_that_never_fits_is_not_blamed_on_the_others() {
        let (cfg, mut u) = runner();
        u.vms = vec![vm("other", 100, None)];
        let e = decide(&cfg, &u, &[], &fresh("huge", 20_000)).unwrap_err().0;
        assert!(e.contains("more than this host's VM memory limit"), "{e}");
        assert!(!e.contains(HOLDERS_RUNNING), "{e}");
    }

    #[test]
    fn a_vm_under_the_cap_is_admitted_on_an_empty_host() {
        let (cfg, u) = runner();
        // A 4 GiB bake on the 7.8 GiB runner, nothing else running.
        let a = decide(&cfg, &u, &[], &fresh("bake", 4096)).unwrap();
        assert!(a.expected_mb >= 4096);
        // Right at the cap still fits.
        let cap = cfg.rss_cap_mb(7_990);
        let at_cap = cap - cap / 11 - 64;
        assert!(decide(&cfg, &u, &[], &fresh("edge", at_cap)).is_ok());
    }

    #[test]
    fn a_vm_bigger_than_the_cap_says_what_it_asked_for_and_the_cap() {
        let (cfg, u) = runner();
        let e = decide(&cfg, &u, &[], &fresh("big", 8192)).unwrap_err().0;
        assert!(
            e.starts_with("'big' needs about 8.0 GiB of memory (8.0 GiB asked)"),
            "{e}"
        );
        assert!(
            e.contains("more than this host's VM memory limit of 6.2 GiB"),
            "{e}"
        );
        assert!(e.contains("CUA_VM_MAX_RSS_FRACTION"), "{e}");
        // Not the "its VMs use 0.0 GiB" message for a host that is empty.
        assert!(!e.contains("its VMs use"), "{e}");
    }

    fn fork_of(name: &str, memory_mb: u64) -> Request {
        Request {
            name: name.into(),
            vcpus: 2,
            memory_mb,
            shared_file: Some(PathBuf::from("/ck/mem.ram")),
            shared_file_mb: memory_mb,
        }
    }

    #[test]
    fn the_first_fork_of_a_checkpoint_counts_its_ram_once() {
        // The bake's fork: a 4 GiB checkpoint, nothing running, 7.8 GiB host.
        let (cfg, u) = runner();
        let a = decide(&cfg, &u, &[], &fork_of("fork", 4096)).unwrap();
        // The file (4 GiB) plus what fits under guest RAM + QEMU's own, not
        // the file plus another full 4 GiB.
        assert_eq!(a.expected_mb, 4096 / 10 + 64);
        assert!(4096 + a.expected_mb <= 4096 + 4096 / 10 + 64);
    }

    #[test]
    fn a_burst_of_forks_is_still_charged_its_worst_case() {
        let (cfg, u) = runner();
        let first = decide(&cfg, &u, &[], &fork_of("f0", 4096)).unwrap();
        let pending = [Pending {
            name: "f0".into(),
            vcpus: 2,
            expected_mb: first.expected_mb,
            at: Instant::now(),
            shared_file: Some(PathBuf::from("/ck/mem.ram")),
            shared_file_mb: 4096,
        }];
        // The file is counted once (by f0); a second fork whose sibling has
        // not settled yet may still write all its RAM, so it is charged the
        // full estimate, and on this host it does not fit.
        let e = decide(&cfg, &u, &pending, &fork_of("f1", 4096))
            .unwrap_err()
            .0;
        assert!(e.contains("VM memory limit"), "{e}");
        // On a host with room it fits, charged the full guest RAM.
        let big = Usage {
            host: host(32_768, 30_000),
            host_cpus: 8,
            ..Default::default()
        };
        let a = decide(&cfg, &big, &pending, &fork_of("f1", 4096)).unwrap();
        assert_eq!(a.expected_mb, 4096);
    }

    #[test]
    fn later_forks_are_estimated_from_settled_siblings() {
        // Once a fork has settled, the next ones are expected to use what it
        // uses (its private pages), and the file is already counted.
        let (cfg, mut u) = runner();
        u.vms.push(VmUse {
            name: "f0".into(),
            vcpus: 2,
            memory_mb: 4096,
            private_mb: 300,
            in_ram_mb: 300,
            shared_file: Some(PathBuf::from("/ck/mem.ram")),
        });
        u.shared.push((PathBuf::from("/ck/mem.ram"), 1_500));
        let a = decide(&cfg, &u, &[], &fork_of("f1", 4096)).unwrap();
        assert_eq!(a.expected_mb, 300);
    }

    #[test]
    fn shared_snapshot_pages_count_once() {
        let u = Usage {
            vms: (0..10)
                .map(|i| vm(&format!("v{i}"), 100, Some("/g/mem.ram")))
                .collect(),
            shared: vec![("/g/mem.ram".into(), 700)],
            host: host(16384, 12000),
            host_cpus: 8,
            hypervisor: None,
        };
        // 10 x 100 private + 700 shared once, not 10 x 800.
        assert_eq!(u.vm_rss_mb(), 1700);
        assert_eq!(u.vcpus(), 10);
    }

    #[test]
    fn estimate_prefers_siblings_then_same_size_then_reservation() {
        let mut u = Usage {
            vms: vec![
                vm("a", 300, Some("/g/1")),
                vm("b", 320, Some("/g/1")),
                vm("c", 900, None),
            ],
            ..Default::default()
        };
        assert_eq!(estimate_mb(&u, &[], &req("n", Some("/g/1"))), 320);
        // Same size, no siblings: all three of 1 GiB.
        assert_eq!(estimate_mb(&u, &[], &req("n", Some("/g/2"))), 320);
        u.vms.clear();
        assert_eq!(estimate_mb(&u, &[], &req("n", None)), 1024);
        // Never under 64 MiB.
        u.vms = vec![vm("tiny", 3, None)];
        assert_eq!(estimate_mb(&u, &[], &req("n", None)), 64);
    }

    #[test]
    fn admits_until_the_rss_cap_then_says_why() {
        let c = cfg();
        // Cap 8 GiB of 16; 7 VMs at 1 GiB each use 7 GiB.
        let mut u = Usage {
            vms: (0..7).map(|i| vm(&format!("v{i}"), 1024, None)).collect(),
            host: host(16384, 9000),
            host_cpus: 8,
            ..Default::default()
        };
        assert_eq!(
            decide(&c, &u, &[], &req("n", None)).unwrap().expected_mb,
            1024
        );
        u.vms.push(vm("v7", 1024, None));
        let e = decide(&c, &u, &[], &req("n", None)).unwrap_err().0;
        assert!(e.contains("VM memory limit"), "{e}");
        assert!(e.contains("max_rss_fraction 0.5"), "{e}");
        assert!(e.contains("CUA_VM_MAX_RSS_FRACTION"), "{e}");
        assert!(e.contains("'n'"), "{e}");
    }

    #[test]
    fn copy_on_write_siblings_fit_many_more_than_reservations() {
        let c = cfg();
        // 8 GiB cap: 60 forks of one 1 GiB world, each 100 MiB private,
        // share 600 MiB: 6.6 GiB, and one more fits.
        let u = Usage {
            vms: (0..60)
                .map(|i| vm(&format!("f{i}"), 100, Some("/w/mem.ram")))
                .collect(),
            shared: vec![("/w/mem.ram".into(), 600)],
            host: host(16384, 9000),
            host_cpus: 16,
            hypervisor: None,
        };
        assert!(decide(&c, &u, &[], &req("n", Some("/w/mem.ram"))).is_ok());
        // A new world's file is counted in full until something maps it.
        let mut r = req("n", Some("/w2/mem.ram"));
        r.shared_file_mb = 4096;
        assert!(decide(&c, &u, &[], &r).is_err());
    }

    /// The bake in `libs/images/linux/tests/bake-world.sh`: a 4 GiB
    /// forkable VM restored from its golden snapshot maps its own 4 GiB
    /// `mem.ram` on an empty 7.8 GiB runner (cap 6.2 GiB). Its RAM file is
    /// its guest RAM, so it needs about 4.5 GiB, not 8 (RAM file + guest RAM
    /// again).
    #[test]
    fn a_vm_alone_on_its_ram_file_counts_its_guest_ram_once() {
        let c = DensityConfig {
            max_rss_fraction: 0.8,
            vcpu_overcommit: 8.0,
            min_available_mb: 1024,
            enabled: true,
        };
        let u = Usage {
            host: host(7_990, 7_400),
            host_cpus: 2,
            ..Default::default()
        };
        let r = Request {
            name: "bake-world".into(),
            vcpus: 2,
            memory_mb: 4096,
            shared_file: Some("/vms/bake-world/mem.ram".into()),
            shared_file_mb: 4096,
        };
        let a = decide(&c, &u, &[], &r).expect("a 4 GiB VM fits an empty 6.2 GiB cap");
        // The file (4096) plus QEMU's own: the ceiling of one 4 GiB VM.
        assert_eq!(a.expected_mb + r.shared_file_mb, vm_ceiling_mb(4096));
        assert_eq!(a.expected_mb, 4096 / 10 + 64);
        // While it launches it reserves that ceiling, not 8 GiB.
        let p = Pending {
            name: r.name.clone(),
            vcpus: 2,
            expected_mb: a.expected_mb,
            at: Instant::now(),
            shared_file: r.shared_file.clone(),
            shared_file_mb: r.shared_file_mb,
        };
        assert_eq!(pending_totals(&u, &[p]).mb, vm_ceiling_mb(4096));
        // Anonymous RAM of the same size is estimated as before.
        let anon = Request {
            shared_file: None,
            shared_file_mb: 0,
            ..r.clone()
        };
        assert_eq!(decide(&c, &u, &[], &anon).unwrap().expected_mb, 4096);
        // A 6 GiB VM on its own file still does not fit a 6.2 GiB cap with
        // QEMU's share on top.
        let big = Request {
            memory_mb: 6144,
            shared_file_mb: 6144,
            ..r.clone()
        };
        let e = decide(&c, &u, &[], &big).unwrap_err().0;
        assert!(e.contains("needs about 6.7 GiB"), "{e}");
        // Once its file is counted (a running fork maps it), a sibling needs
        // only what siblings use privately.
        let u = Usage {
            vms: vec![VmUse {
                memory_mb: 4096,
                ..vm("f0", 300, Some("/vms/bake-world/mem.ram"))
            }],
            shared: vec![("/vms/bake-world/mem.ram".into(), 2000)],
            ..u
        };
        assert_eq!(decide(&c, &u, &[], &r).unwrap().expected_mb, 300);
    }

    #[test]
    fn vcpu_overcommit_limits_vcpus() {
        let c = cfg();
        let u = Usage {
            vms: (0..31).map(|i| vm(&format!("v{i}"), 10, None)).collect(),
            host: host(1 << 20, 1 << 20),
            host_cpus: 8,
            ..Default::default()
        };
        // 4x of 8 CPUs: 32 vCPUs.
        assert!(decide(&c, &u, &[], &req("n", None)).is_ok());
        let mut two = req("n", None);
        two.vcpus = 2;
        let e = decide(&c, &u, &[], &two).unwrap_err().0;
        assert!(e.contains("31 vCPUs on 8 CPUs"), "{e}");
        assert!(e.contains("vcpu_overcommit 4x allows 32"), "{e}");
    }

    #[test]
    fn pending_vms_count_until_they_are_measured() {
        let c = cfg();
        let u = Usage {
            vms: vec![vm("a", 200, None)],
            host: host(16384, 15000),
            host_cpus: 2,
            ..Default::default()
        };
        let p = |name: &str| Pending {
            name: name.into(),
            vcpus: 1,
            expected_mb: 1024,
            at: Instant::now(),
            shared_file: None,
            shared_file_mb: 0,
        };
        // 8 vCPUs allowed: 1 running + 7 pending = 8, so a 9th is refused
        // even though none of the pending ones is measured yet.
        let pending: Vec<Pending> = (0..7).map(|i| p(&format!("p{i}"))).collect();
        assert!(
            decide(&c, &u, &pending, &req("n", None))
                .unwrap_err()
                .0
                .contains("vCPU")
        );
        // A pending VM that is measured counts once (the larger of the two).
        let pending = vec![p("a")];
        assert!(decide(&c, &u, &pending, &req("n", None)).is_ok());
        assert_eq!(headroom_mb(&c, &u, &pending), Some(8192 - 1024));
    }

    fn pend(name: &str, expected_mb: u64, shared: Option<(&str, u64)>) -> Pending {
        Pending {
            name: name.into(),
            vcpus: 1,
            expected_mb,
            at: Instant::now(),
            shared_file: shared.map(|(f, _)| PathBuf::from(f)),
            shared_file_mb: shared.map_or(0, |(_, mb)| mb),
        }
    }

    /// A 32 GiB host that allows its VMs 24.6 GiB, as in the failing run.
    fn small_host() -> (DensityConfig, Option<HostMemory>) {
        (
            DensityConfig {
                max_rss_fraction: 0.8,
                vcpu_overcommit: 8.0,
                min_available_mb: 1024,
                enabled: true,
            },
            host(31_539, 28_000),
        )
    }

    #[test]
    fn settled_vms_count_what_they_use_not_their_guest_size() {
        let (c, h) = small_host();
        // 20 VMs of 2 GiB guest RAM that use 600 MiB each: 12 GiB, not 40.
        let mut r = req("n", None);
        r.memory_mb = 2048;
        let u = Usage {
            vms: (0..20)
                .map(|i| VmUse {
                    memory_mb: 2048,
                    ..vm(&format!("v{i}"), 600, None)
                })
                .collect(),
            host: h,
            host_cpus: 16,
            ..Default::default()
        };
        assert_eq!(u.vm_rss_mb(), 12_000);
        let a = decide(&c, &u, &[], &r).unwrap();
        // The next one is expected to need what its settled peers use.
        assert_eq!(a.expected_mb, 600);
        // And 22 more fit, up to the cap (24.6 GiB = 42 x 600 MiB), not one
        // fewer.
        let u40 = Usage {
            vms: (0..42)
                .map(|i| VmUse {
                    memory_mb: 2048,
                    ..vm(&format!("v{i}"), 600, None)
                })
                .collect(),
            ..u.clone()
        };
        let u41 = Usage {
            vms: u40.vms[..41].to_vec(),
            ..u40.clone()
        };
        assert!(decide(&c, &u41, &[], &r).is_ok());
        let e = decide(&c, &u40, &[], &r).unwrap_err().0;
        assert!(e.contains("its VMs use 24.6 GiB"), "{e}");
    }

    #[test]
    fn booting_vms_count_at_guest_size_until_their_launch_finishes() {
        let (c, h) = small_host();
        let mut r = req("n", None);
        r.memory_mb = 2048;
        // Nothing has settled, so there is nothing to estimate from: each
        // booting VM is expected to need its guest RAM (2 GiB), whatever it
        // holds so far.
        let u = Usage {
            vms: (0..8)
                .map(|i| VmUse {
                    memory_mb: 2048,
                    ..vm(&format!("b{i}"), 150, None)
                })
                .collect(),
            host: h,
            host_cpus: 16,
            ..Default::default()
        };
        let booting: Vec<Pending> = (0..8).map(|i| pend(&format!("b{i}"), 2048, None)).collect();
        assert_eq!(estimate_mb(&u, &booting, &r), 2048);
        // 8 x 2 GiB = 16 GiB reserved, a 9th and 10th fit under 24.6 ...
        assert!(decide(&c, &u, &booting, &r).is_ok());
        // ... and once their launch finished (pending dropped) they are
        // counted at the 150 MiB they hold, and the estimate follows.
        assert_eq!(estimate_mb(&u, &[], &r), 150);
        let e = {
            let more: Vec<Pending> = (8..12)
                .map(|i| pend(&format!("c{i}"), 2048, None))
                .collect();
            let mut all = booting.clone();
            all.extend(more);
            decide(&c, &u, &all, &r).unwrap_err().0
        };
        // 8 x 2 GiB + 4 x 2 GiB booting leaves no room for another 2 GiB.
        assert!(e.contains("VM memory limit"), "{e}");
        assert!(e.contains("its VMs use 24.0 GiB"), "{e}");
    }

    #[test]
    fn a_pending_vm_and_its_measurement_count_once() {
        let (c, h) = small_host();
        let u = Usage {
            vms: vec![vm("a", 700, None)],
            host: h,
            host_cpus: 16,
            ..Default::default()
        };
        // Expected 2048, holds 700: 2048 in all, not 2748.
        let t = pending_totals(&u, &[pend("a", 2048, None)]);
        assert_eq!(t.mb, 2048 - 700);
        assert_eq!(t.launching, 0);
        // Holds more than expected: what it holds, nothing added.
        let t = pending_totals(&u, &[pend("a", 500, None)]);
        assert_eq!(t.mb, 0);
        // Not started yet: all of it, and its vCPUs.
        let t = pending_totals(&u, &[pend("ghost", 2048, None)]);
        assert_eq!((t.mb, t.vcpus, t.launching), (2048, 1, 1));
        let _ = c;
    }

    #[test]
    fn pending_vms_of_one_snapshot_count_its_ram_file_once() {
        let (c, h) = small_host();
        let mut r = req("n", Some("/ck/mem.ram"));
        r.memory_mb = 2048;
        r.shared_file_mb = 2048;
        // 30 forks admitted a moment ago, none measured yet, all mapping one
        // 2 GiB file: the file once (2 GiB) plus 30 x 100 MiB of their own.
        let pending: Vec<Pending> = (0..30)
            .map(|i| pend(&format!("f{i}"), 100, Some(("/ck/mem.ram", 2048))))
            .collect();
        let u = Usage {
            host: h,
            host_cpus: 64,
            ..Default::default()
        };
        assert_eq!(pending_totals(&u, &pending).mb, 30 * 100 + 2048);
        let a = decide(&c, &u, &pending, &r);
        assert!(a.is_ok(), "{a:?}");
        // When a running fork shows 700 MiB of the file resident, only the
        // rest of it is still reserved.
        let u = Usage {
            vms: vec![vm("f0", 100, Some("/ck/mem.ram"))],
            shared: vec![("/ck/mem.ram".into(), 700)],
            host: h,
            host_cpus: 64,
            ..Default::default()
        };
        // 29 unmeasured pending VMs at 100 MiB each, f0 already measured
        // at what it was expected to use (adds nothing), and the part of the
        // 2048 MiB RAM file not resident yet (700 MiB is).
        let f0_rest = 0;
        assert_eq!(
            pending_totals(&u, &pending).mb,
            29 * 100 + f0_rest + (2048 - 700)
        );
        // Another snapshot's file is a new cost, and is refused when it does
        // not fit.
        let mut big = req("n", Some("/other/mem.ram"));
        big.memory_mb = 2048;
        big.shared_file_mb = 30_000;
        assert!(decide(&c, &u, &pending, &big).is_err());
    }

    #[test]
    fn the_estimate_ignores_vms_still_booting() {
        // A burst: 3 settled VMs of 800 MiB, 40 just started with 100 MiB
        // each. The median over all would be 100; a new VM is expected to
        // end like the settled ones.
        let mut vms: Vec<VmUse> = (0..3).map(|i| vm(&format!("s{i}"), 800, None)).collect();
        vms.extend((0..40).map(|i| vm(&format!("b{i}"), 100, None)));
        let u = Usage {
            vms,
            ..Default::default()
        };
        let booting: Vec<Pending> = (0..40).map(|i| pend(&format!("b{i}"), 800, None)).collect();
        assert_eq!(estimate_mb(&u, &[], &req("n", None)), 100);
        assert_eq!(estimate_mb(&u, &booting, &req("n", None)), 800);
        assert_eq!(typical_vm_mb(&u, &booting), Some(800));
    }

    /// macOS runs at most `kern.hv.max_address_spaces` (128) VMs at once,
    /// whatever the memory: past it QEMU fails with HV_NO_RESOURCES
    /// (measured on an M2 Max: the 129th VM).
    #[test]
    fn the_hypervisor_vm_limit_refuses_with_its_reason() {
        let c = cfg();
        let mut u = Usage {
            host: host(1 << 20, 1 << 20),
            host_cpus: 1024,
            hypervisor: Some(HypervisorSlots {
                max: 128,
                used: 127,
            }),
            ..Default::default()
        };
        assert!(decide(&c, &u, &[], &req("n", None)).is_ok());
        // A VM admitted but not launched yet takes the last slot.
        let p = Pending {
            name: "p".into(),
            vcpus: 1,
            expected_mb: 64,
            at: Instant::now(),
            shared_file: None,
            shared_file_mb: 0,
        };
        let e = decide(&c, &u, &[p], &req("n", None)).unwrap_err().0;
        assert!(
            e.contains("at most 128 VMs") && e.contains("kern.hv.max_address_spaces"),
            "{e}"
        );
        u.hypervisor = Some(HypervisorSlots {
            max: 128,
            used: 128,
        });
        assert!(decide(&c, &u, &[], &req("n", None)).is_err());
        assert_eq!(headroom_mb(&c, &u, &[]), Some(0));
    }

    #[test]
    fn the_available_floor_and_critical_pressure_refuse() {
        let c = cfg();
        let mut u = Usage {
            host: host(16384, 1500),
            host_cpus: 8,
            ..Default::default()
        };
        let e = decide(&c, &u, &[], &req("n", None)).unwrap_err().0;
        assert!(e.contains("available"), "{e}");
        u.host = Some(HostMemory {
            total_mb: 16384,
            available_mb: 16000,
            compressed_mb: 0,
            pressure: Pressure::Critical,
        });
        let e = decide(&c, &u, &[], &req("n", None)).unwrap_err().0;
        assert!(e.contains("critical"), "{e}");
        assert_eq!(headroom_mb(&c, &u, &[]), Some(0));
    }

    #[test]
    fn disabled_or_unknown_memory_admits() {
        let mut c = cfg();
        c.enabled = false;
        let u = Usage {
            host: host(1024, 0),
            host_cpus: 1,
            ..Default::default()
        };
        assert!(decide(&c, &u, &[], &req("n", None)).is_ok());
        c.enabled = true;
        let u = Usage {
            host: None,
            host_cpus: 1,
            ..Default::default()
        };
        assert!(decide(&c, &u, &[], &req("n", None)).is_ok());
    }

    #[test]
    fn config_from_env() {
        let c = DensityConfig::from_lookup(|k| match k {
            "CUA_VM_MAX_RSS_FRACTION" => Some("0.6".into()),
            "CUA_VM_VCPU_OVERCOMMIT" => Some("6".into()),
            "CUA_VM_MIN_AVAILABLE_MB" => Some("2048".into()),
            _ => None,
        });
        assert_eq!(
            (
                c.max_rss_fraction,
                c.vcpu_overcommit,
                c.min_available_mb,
                c.enabled
            ),
            (0.6, 6.0, 2048, true)
        );
        // Out of range values keep the defaults.
        let c = DensityConfig::from_lookup(|k| match k {
            "CUA_VM_MAX_RSS_FRACTION" => Some("1.5".into()),
            "CUA_VM_VCPU_OVERCOMMIT" => Some("0.5".into()),
            "CUA_VM_ADMISSION" => Some("off".into()),
            _ => None,
        });
        assert_eq!(c.max_rss_fraction, DEFAULT_MAX_RSS_FRACTION);
        assert_eq!(c.vcpu_overcommit, DEFAULT_VCPU_OVERCOMMIT);
        assert!(!c.enabled);
        assert_eq!(DensityConfig::default().floor_mb(98304), 8192);
        assert_eq!(DensityConfig::default().floor_mb(8192), 1024);
        assert_eq!(DensityConfig::default().vcpu_limit(12), 96);
    }

    /// A host with room for everything a sane request asks.
    fn roomy() -> Usage {
        Usage {
            host: host(1 << 20, 1 << 20),
            host_cpus: 8,
            ..Default::default()
        }
    }

    #[test]
    fn a_huge_vcpu_count_is_refused_not_wrapped() {
        let c = cfg();
        let mut u = roomy();
        u.vms = vec![vm("a", 100, None)];
        // 1 running + u32::MAX wraps to 0 in u32; + (u32::MAX - 1) is exactly
        // u32::MAX.
        for vcpus in [u32::MAX, u32::MAX - 1, 32] {
            let r = Request {
                vcpus,
                ..req("n", None)
            };
            let e = decide(&c, &u, &[], &r).unwrap_err().0;
            assert!(e.contains("VM CPU limit"), "{vcpus}: {e}");
        }
        let fits = Request {
            vcpus: 31,
            ..req("n", None)
        };
        assert!(decide(&c, &u, &[], &fits).is_ok());

        // The same through a pending VM and through the running ones.
        let p = Pending {
            vcpus: u32::MAX,
            ..pend("p", 64, None)
        };
        assert!(decide(&c, &u, &[p.clone(), p], &req("n", None)).is_err());
        u.vms = vec![
            VmUse {
                vcpus: u32::MAX,
                ..vm("a", 100, None)
            },
            vm("b", 100, None),
        ];
        assert_eq!(u.vcpus(), u64::from(u32::MAX) + 1);
        assert!(decide(&c, &u, &[], &req("n", None)).is_err());

        // A limit that saturates at u32::MAX is still a limit.
        let c = DensityConfig {
            vcpu_overcommit: 1e12,
            ..cfg()
        };
        assert_eq!(c.vcpu_limit(8), u32::MAX);
        assert!(decide(&c, &u, &[], &req("n", None)).is_err());
    }

    #[test]
    fn a_huge_memory_request_is_refused_not_wrapped() {
        let c = cfg();
        // From the first size whose 10% + 64 MiB no longer fits u64 upwards.
        let edge = u64::MAX / 11 * 10;
        for memory_mb in [edge - 100, edge, u64::MAX - 64, u64::MAX] {
            for shared in [None, Some("/g/1")] {
                let r = Request {
                    memory_mb,
                    shared_file_mb: memory_mb,
                    ..req("n", shared)
                };
                let e = decide(&c, &roomy(), &[], &r).unwrap_err().0;
                assert!(e.contains(NEVER_FITS), "{memory_mb}: {e}");
            }
        }
        assert_eq!(vm_ceiling_mb(u64::MAX), u64::MAX);
    }

    #[test]
    fn huge_totals_and_floors_refuse_and_leave_no_headroom() {
        let c = cfg();
        let mut u = roomy();
        // Running VMs, shared files and pending VMs, each summing past u64.
        u.vms = vec![vm("a", u64::MAX, None), vm("b", 1024, None)];
        assert_eq!(u.vm_rss_mb(), u64::MAX);
        assert!(decide(&c, &u, &[], &req("n", None)).is_err());
        assert_eq!(headroom_mb(&c, &u, &[]), Some(0));

        let mut u = roomy();
        u.shared = vec![("/g/1".into(), u64::MAX), ("/g/2".into(), 1024)];
        assert!(decide(&c, &u, &[], &req("n", None)).is_err());
        assert_eq!(headroom_mb(&c, &u, &[]), Some(0));

        let pending = [
            pend("p", u64::MAX, Some(("/g/1", u64::MAX))),
            pend("q", 1024, None),
        ];
        assert_eq!(pending_totals(&roomy(), &pending).mb, u64::MAX);
        assert!(decide(&c, &roomy(), &pending, &req("n", None)).is_err());
        assert_eq!(headroom_mb(&c, &roomy(), &pending), Some(0));

        // A floor set past u64 (the setting is read as a float).
        let c = DensityConfig {
            min_available_mb: u64::MAX,
            ..cfg()
        };
        let e = decide(&c, &roomy(), &[], &req("n", None)).unwrap_err().0;
        assert!(e.contains("available"), "{e}");
        assert_eq!(headroom_mb(&c, &roomy(), &[]), Some(0));
    }

    #[test]
    fn a_full_hypervisor_count_does_not_wrap() {
        let mut u = roomy();
        u.hypervisor = Some(HypervisorSlots {
            max: u32::MAX,
            used: u32::MAX,
        });
        let pending = [pend("p", 64, None)];
        let e = decide(&cfg(), &u, &pending, &req("n", None)).unwrap_err().0;
        assert!(e.contains("hypervisor"), "{e}");
        assert_eq!(headroom_mb(&cfg(), &u, &pending), Some(0));
    }

    #[test]
    fn windows_memory_is_the_commit_charge_and_what_of_it_is_in_ram() {
        let m = ProcessMemory::windows(4 << 30, 300 << 20);
        assert_eq!((m.private, m.in_ram), (4 << 30, 300 << 20));
        // Shared pages in the working set are not the process's own.
        let m = ProcessMemory::windows(10 << 20, 50 << 20);
        assert_eq!((m.private, m.in_ram), (10 << 20, 10 << 20));
        let m = ProcessMemory::touched(300 << 20);
        assert_eq!((m.private, m.in_ram), (300 << 20, 300 << 20));
    }

    /// Windows commits a VM's whole guest RAM as it starts, while available
    /// physical memory falls only as the guest touches it: until the launch
    /// finishes, the rest is still to come out of what is available.
    #[test]
    fn committed_memory_not_yet_in_ram_is_still_owed_by_the_host() {
        let c = cfg();
        let mut u = Usage {
            vms: vec![VmUse {
                in_ram_mb: 100,
                ..vm("a", 4096, None)
            }],
            host: host(16384, 6000),
            host_cpus: 8,
            ..Default::default()
        };
        let pending = [pend("a", 4096, None)];
        let t = pending_totals(&u, &pending);
        // The limit already counts all of it; available memory does not.
        assert_eq!((t.mb, t.from_available_mb), (0, 3996));
        assert_eq!(headroom_mb(&c, &u, &pending), Some(6000 - 3996 - 1024));
        let e = decide(&c, &u, &pending, &req("n", None)).unwrap_err().0;
        assert!(e.contains("available"), "{e}");
        // All in RAM: nothing more to come.
        u.vms[0].in_ram_mb = 4096;
        assert_eq!(pending_totals(&u, &pending).from_available_mb, 0);
        assert!(decide(&c, &u, &pending, &req("n", None)).is_ok());
    }

    /// The cheap `/proc/<pid>/status` counters report what `smaps_rollup`
    /// does (which walks the page tables), and see touched memory.
    #[test]
    #[cfg(target_os = "linux")]
    fn private_memory_from_status_matches_smaps() {
        let mut ballast = vec![0u8; 96 << 20];
        for p in ballast.iter_mut().step_by(4096) {
            *p = 1;
        }
        let pid = std::process::id();
        let fast = process_private_mb(pid).unwrap();
        let t = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).unwrap();
        let slow = (imp::kb_for_test(&t, "Anonymous:").unwrap()
            + imp::kb_for_test(&t, "Swap:").unwrap_or(0))
            / 1024;
        assert!(fast >= 90, "touched 96 MiB, measured {fast}");
        assert!(
            fast.abs_diff(slow) <= 24,
            "status {fast} MiB vs smaps_rollup {slow} MiB"
        );
        std::hint::black_box(&ballast);
    }

    #[test]
    #[cfg(windows)]
    fn measures_this_windows_process() {
        let u = measure(&[("me".into(), std::process::id(), 2, 1024, None)]);
        assert_eq!(u.vms.len(), 1);
        assert!(u.vms[0].in_ram_mb <= u.vms[0].private_mb, "{u:?}");
        let h = u.host.unwrap();
        assert!(h.available_mb <= h.total_mb, "{h:?}");
    }

    #[test]
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn measures_this_process_and_host() {
        let h = host_memory().unwrap();
        assert!(h.total_mb > 256 && h.available_mb <= h.total_mb, "{h:?}");
        let me = process_private_mb(std::process::id()).unwrap();
        assert!(me < h.total_mb);
        // A file just written is (mostly) in the page cache.
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("ram");
        std::fs::write(&f, vec![7u8; 8 << 20]).unwrap();
        let r = file_resident_mb(&f).unwrap();
        assert!(r <= 8, "{r}");
        assert_eq!(process_private_mb(u32::MAX >> 1), None);
        #[cfg(target_os = "macos")]
        {
            let hv = imp::hypervisor_slots().unwrap();
            assert!(hv.max >= 1 && hv.used <= hv.max + 64, "{hv:?}");
        }
        let u = measure(&[("me".into(), std::process::id(), 2, 1024, Some(f.clone()))]);
        assert_eq!(u.vms.len(), 1);
        assert_eq!(u.shared.len(), 1);
        assert!(u.host_cpus >= 1);
    }
}
