//! Cache budget and least-recently-used garbage collection.
//!
//! Rules, in order:
//!
//! 1. Nothing a sandbox references is removed (running, stopped or named:
//!    an overlay's backing disk, an image a container uses, a volume a
//!    container mounts). Sandboxes and checkpoints themselves are never
//!    evicted; `cua sb rm` removes them.
//! 2. Nothing another process is writing is removed (`.lock` files, fresh
//!    `.partial` downloads, a Lume base still pulling).
//! 3. Docker objects are removed only when the SDK created them
//!    (`ai.cua.managed=true`, the `cua-vmm/` repositories) or pulled them
//!    (the pull ledger); an image is removed by the SDK's own reference and
//!    never forced.
//! 4. Orphans are always removed: abandoned partial downloads, frozen QEMU
//!    layers no entry uses, records of objects deleted elsewhere. What VM
//!    disks sit on (QEMU layers and golden snapshots) is only removed by
//!    `cua-vmm`, under the lock it makes disks under; while a disk is being
//!    made or an entry cannot be read, all of it stays.
//! 5. Then, while the cache is over budget, the least recently used
//!    evictable entry goes first. Entries used within the grace period stay
//!    (a sandbox being created right now may be about to use them).
//!    `--all` evicts every eligible entry regardless of the budget.
//! 6. Automatic and budget eviction follow [`BASE_POLICY`] for base images
//!    (a macOS base is ~25-30 GB, often more than the whole automatic
//!    budget): see [`BasePolicy`]. `--all` is explicit and removes every
//!    base no sandbox uses.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::Serialize;

use crate::lume::LumeApi;
use crate::scan::{Item, Report, Scanner, Target, builds, unix};
use cua_image::cache::{CacheLock, LOCK_STALE};
use cua_vmm::container::ledger::PullLedger;
use cua_vmm::disk::{Budget, CacheConfig, LAST_USED, format_size, last_used};
use cua_vmm::lume::{OwnedKind, OwnedVms, warm_vm_names};

/// Grace period of automatic collections.
pub const AUTO_GRACE: Duration = Duration::from_secs(10 * 60);
/// Grace period of `cua cache prune`.
pub const MANUAL_GRACE: Duration = Duration::from_secs(2 * 60);
/// Minimum spacing of automatic collections.
pub const AUTO_MIN_INTERVAL: Duration = Duration::from_secs(30);
/// A GC lock of a cua that locked by the file's existence is broken when it is
/// older than this.
const STALE_LOCK: Duration = Duration::from_secs(3600);
/// How automatic and budget eviction (the daemon, the cleanup after pulls
/// and builds, `cua cache prune` without `--all`) treat base images. An
/// explicit `cua cache prune --all` ignores it (it still never removes a
/// base a sandbox uses).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BasePolicy {
    /// Never evict a base that is in use: one a Space or VM was cloned from
    /// ([`Item::referenced_by`]) or the current pinned macOS or Linux base of
    /// this release. Also keep a Lume base pulled after every base in use (the
    /// base of a create that failed or was interrupted) until a create from
    /// a newer base succeeds, so a retry clones from cache instead of
    /// pulling ~25 GB again. Older, unused bases still go.
    // Open question: this or a 30-day expiry (an
    // `ExpireAfter(Duration)` variant letting a base unused for 30 days go
    // even when pinned or kept for a retry). Changing `BASE_POLICY` is the switch.
    NeverAutoEvictInUse,
}

/// The policy in force.
pub const BASE_POLICY: BasePolicy = BasePolicy::NeverAutoEvictInUse;

/// Why budget eviction kept a base image.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "reason", rename_all = "kebab-case")]
pub enum KeepReason {
    /// A Space or VM was cloned from it (their names).
    InUse {
        /// Sandbox names.
        by: Vec<String>,
    },
    /// The current pinned base of this release.
    CurrentPin {
        /// The pinned reference.
        reference: String,
    },
    /// A Lume base pulled after every base a sandbox uses: a create from it
    /// failed or was interrupted, and no later create from a newer base has
    /// succeeded.
    NoNewerBaseInUse,
    /// One of the two newest filesystems the warm pool saved with the apps
    /// installed: evicting it makes the next start prepare a member for
    /// minutes.
    LatestPrepared,
}

impl std::fmt::Display for KeepReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KeepReason::InUse { by } => write!(f, "in use by {}", by.join(", ")),
            KeepReason::CurrentPin { reference } => write!(f, "current pinned base {reference}"),
            KeepReason::NoNewerBaseInUse => {
                f.write_str("kept for a retry: no newer base is in use")
            }
            KeepReason::LatestPrepared => f.write_str("a recent prepared warm-pool filesystem"),
        }
    }
}

/// One base image budget eviction kept.
#[derive(Clone, Debug, Serialize)]
pub struct KeptBase {
    /// The base.
    pub name: String,
    /// Kind (`lume-base`, `containerdisk`, `rootfs`, `pulled-image`).
    pub kind: String,
    /// Bytes.
    pub bytes: u64,
    /// Why.
    #[serde(flatten)]
    pub why: KeepReason,
}

/// A pinned base reference of this release and the digest the catalog
/// verified it at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pin {
    /// Repository and tag (`ghcr.io/trycua/macos:26`).
    pub reference: String,
    /// `sha256:..`, when the catalog records one.
    pub digest: Option<String>,
}

/// The current pinned macOS and Linux bases: the canonical default of each
/// OS (the `CUA_IMAGE_<OS>` override replaces it) and its `-disk` variant,
/// at the catalog's digest.
pub fn current_pins() -> Vec<Pin> {
    use cua_image::canonical::{CanonicalOs, canonical_for};
    let mut out = Vec::new();
    for os in [CanonicalOs::Macos, CanonicalOs::Linux] {
        let base = canonical_for(os, None);
        for r in [base.clone(), format!("{base}-disk")] {
            let digest = cua_image::catalog::find(&r).and_then(|e| e.digest.clone());
            if r == base || digest.is_some() {
                out.push(Pin {
                    reference: r,
                    digest,
                });
            }
        }
    }
    out
}

/// The pin `reference` (`repo:tag`, `repo:tag@sha256:..`, `repo@sha256:..`)
/// names: the same digest, else the same tag when either has no digest.
fn pinned_by<'a>(reference: &str, pins: &'a [Pin]) -> Option<&'a Pin> {
    let (name, digest) = match reference.split_once('@') {
        Some((n, d)) => (n, Some(d)),
        None => (reference, None),
    };
    pins.iter().find(|p| match (digest, p.digest.as_deref()) {
        (Some(d), Some(pd)) => d == pd,
        _ => name == p.reference,
    })
}

/// Kinds that are base images (what sandboxes are created from).
fn is_base(kind: &str) -> bool {
    matches!(
        kind,
        "lume-base" | "containerdisk" | "rootfs" | "pulled-image"
    )
}

/// The base images [`BASE_POLICY`] keeps from automatic and budget
/// eviction (indices into `report.items`), with why. Pure.
pub fn kept_bases(report: &Report, pins: &[Pin]) -> HashMap<usize, KeepReason> {
    let BasePolicy::NeverAutoEvictInUse = BASE_POLICY;
    let mut out = HashMap::new();
    for (n, i) in report.items.iter().enumerate() {
        if i.orphan || !i.category.is_cache() || !is_base(&i.kind) {
            continue;
        }
        if !i.referenced_by.is_empty() {
            out.insert(
                n,
                KeepReason::InUse {
                    by: i.referenced_by.clone(),
                },
            );
            continue;
        }
        // A containerDisk's name lists every reference that names it.
        let refs = std::iter::once(i.location.as_str()).chain(i.name.split(", "));
        if let Some(p) = refs.filter_map(|r| pinned_by(r, pins)).next() {
            out.insert(
                n,
                KeepReason::CurrentPin {
                    reference: p.reference.clone(),
                },
            );
        }
    }
    // A create that failed or was interrupted leaves its base unused: keep
    // every Lume base pulled after the newest one a sandbox uses (all of
    // them while none is in use), so the retry clones from cache. A later
    // create that succeeds from a newer base releases the older ones.
    let in_use_since = report
        .items
        .iter()
        .filter(|i| i.kind == "lume-base" && !i.orphan && !i.referenced_by.is_empty())
        .filter_map(|i| i.created)
        .max();
    for (n, i) in report.items.iter().enumerate() {
        let newer = match (i.created, in_use_since) {
            (_, None) => true,
            (Some(c), Some(t)) => c > t,
            (None, Some(_)) => false,
        };
        if i.kind == "lume-base" && !i.orphan && newer {
            out.entry(n).or_insert(KeepReason::NoNewerBaseInUse);
        }
    }
    // The warm pool's saved filesystems are rebuilt in minutes and are
    // bigger than a small budget leaves room for: the newest two stay.
    let mut prepared: Vec<(usize, u64)> = report
        .items
        .iter()
        .enumerate()
        .filter(|(_, i)| !i.orphan && i.category.is_cache() && i.kind == "prepared")
        .map(|(n, i)| (n, i.created.unwrap_or(0)))
        .collect();
    prepared.sort_by_key(|(_, c)| std::cmp::Reverse(*c));
    for (n, _) in prepared.into_iter().take(2) {
        out.entry(n).or_insert(KeepReason::LatestPrepared);
    }
    out
}

/// Options of one collection.
#[derive(Clone, Copy, Debug)]
pub struct GcOptions {
    /// Evict every eligible entry, not just enough to meet the budget.
    pub all: bool,
    /// Report only.
    pub dry_run: bool,
    /// Budget override (default: the configured one).
    pub budget: Option<Budget>,
    /// Entries used more recently than this stay.
    pub grace: Duration,
    /// The clock.
    pub now: SystemTime,
}

impl Default for GcOptions {
    fn default() -> Self {
        Self {
            all: false,
            dry_run: false,
            budget: None,
            grace: MANUAL_GRACE,
            now: SystemTime::now(),
        }
    }
}

/// One removal.
#[derive(Clone, Debug, Serialize)]
pub struct Removed {
    /// What.
    pub item: Item,
    /// Why (`orphan`, `budget`, `all`).
    pub reason: String,
    /// The removal failed (the entry stays).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// What a collection did.
#[derive(Clone, Debug, Serialize)]
pub struct GcReport {
    /// Cache bytes before.
    pub before: u64,
    /// Cache bytes after (planned, for a dry run).
    pub after: u64,
    /// Bytes freed (planned, for a dry run), orphans included.
    pub freed: u64,
    /// Budget in bytes (`None`: no limit).
    pub budget: Option<u64>,
    /// Removals.
    pub removed: Vec<Removed>,
    /// Cache entries kept because a sandbox uses them.
    pub kept_referenced: usize,
    /// Base images kept over budget by [`BASE_POLICY`], with why.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub kept_bases: Vec<KeptBase>,
    /// Report only.
    pub dry_run: bool,
    /// What could not be inspected, and was kept.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Why nothing ran (lock held, automatic GC off).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
}

impl GcReport {
    fn skipped(why: impl Into<String>) -> Self {
        Self {
            before: 0,
            after: 0,
            freed: 0,
            budget: None,
            removed: vec![],
            kept_referenced: 0,
            kept_bases: vec![],
            dry_run: false,
            notes: vec![],
            skipped: Some(why.into()),
        }
    }
}

/// Whether GC may evict `item` at `now` (cache, unreferenced, idle for the
/// grace period, not being written).
pub fn eligible(item: &Item, now: SystemTime, grace: Duration) -> bool {
    let idle = match item.last_used {
        Some(t) => unix(now).saturating_sub(t) >= grace.as_secs(),
        None => true,
    };
    item.evictable
        && item.category.is_cache()
        && item.referenced_by.is_empty()
        && !item.in_progress
        && item.target != Target::None
        && idle
}

/// What one collection would do.
#[derive(Clone, Debug, Default)]
pub struct Plan {
    /// Removals: indices into `report.items` with a reason.
    pub remove: Vec<(usize, &'static str)>,
    /// Base images [`BASE_POLICY`] kept while the cache was over budget,
    /// with why (empty when under budget or for `--all`).
    pub kept: Vec<(usize, KeepReason)>,
}

/// The removals for `report`: indices into `report.items` with a reason.
/// Pure: the clock and the budget come in, nothing is touched. Uses this
/// release's [`current_pins`].
pub fn plan(
    report: &Report,
    budget: Option<u64>,
    all: bool,
    now: SystemTime,
    grace: Duration,
) -> Vec<(usize, &'static str)> {
    plan_with(report, budget, all, now, grace, &current_pins()).remove
}

/// [`plan`] with explicit pins, and the bases it kept.
pub fn plan_with(
    report: &Report,
    budget: Option<u64>,
    all: bool,
    now: SystemTime,
    grace: Duration,
    pins: &[Pin],
) -> Plan {
    let mut out: Vec<(usize, &'static str)> = report
        .items
        .iter()
        .enumerate()
        .filter(|(_, i)| i.orphan && i.referenced_by.is_empty() && i.target != Target::None)
        .map(|(n, _)| (n, "orphan"))
        .collect();
    let mut cands: Vec<(usize, &Item)> = report
        .items
        .iter()
        .enumerate()
        .filter(|(_, i)| !i.orphan && eligible(i, now, grace))
        .collect();
    // Least recently used first; unknown use counts as oldest; ties by
    // size (larger first frees more).
    cands.sort_by(|(_, a), (_, b)| {
        a.last_used
            .unwrap_or(0)
            .cmp(&b.last_used.unwrap_or(0))
            .then(b.bytes.cmp(&a.bytes))
    });
    if all {
        out.extend(cands.iter().map(|(n, _)| (*n, "all")));
        return Plan {
            remove: out,
            kept: vec![],
        };
    }
    let Some(budget) = budget else {
        return Plan {
            remove: out,
            kept: vec![],
        };
    };
    let mut keep = kept_bases(report, pins);
    let mut total = report.cache_bytes;
    let over = total > budget;
    for (n, i) in cands.iter().filter(|(n, _)| !keep.contains_key(n)) {
        if total <= budget {
            break;
        }
        total = total.saturating_sub(i.bytes);
        out.push((*n, "budget"));
    }
    // Report what the policy kept: bases eviction would otherwise have
    // reached (eligible) and bases a sandbox uses.
    let mut kept: Vec<(usize, KeepReason)> = if over {
        let reached = |n: &usize| {
            cands.iter().any(|(c, _)| c == n) || !report.items[*n].referenced_by.is_empty()
        };
        keep.drain().filter(|(n, _)| reached(n)).collect()
    } else {
        vec![]
    };
    kept.sort_by_key(|(n, _)| *n);
    Plan { remove: out, kept }
}

/// What the one layer collection of a run did, or why it did not run.
type Swept = Result<Vec<(PathBuf, std::io::Result<()>)>, String>;

/// How the removal of layer `path` went in `swept`.
fn layer_removed(swept: &Swept, path: &Path) -> Result<(), String> {
    let swept = swept.as_ref().map_err(Clone::clone)?;
    match swept.iter().find(|(p, _)| p == path) {
        Some((_, r)) => r.as_ref().map(|_| ()).map_err(|e| e.to_string()),
        // A VM delete collected it since the scan.
        None if !path.exists() => Ok(()),
        None => Err("in use since the scan".into()),
    }
}

/// Removes `path`, with all below it. A folder that may not be written, as an
/// image may have them, is made writable first.
fn delete(path: &Path) -> std::io::Result<()> {
    let is_dir = match std::fs::symlink_metadata(path) {
        Ok(m) => m.is_dir(),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let removed = match is_dir {
        false => std::fs::remove_file(path),
        true => std::fs::remove_dir_all(path).or_else(|e| {
            if e.kind() != ErrorKind::PermissionDenied {
                return Err(e);
            }
            make_writable(path)?;
            std::fs::remove_dir_all(path)
        }),
    };
    removed.or_else(|e| match e.kind() {
        ErrorKind::NotFound => Ok(()),
        _ => Err(e),
    })
}

/// Lets this user empty `dir` and every folder below it. Follows no symlink.
fn make_writable(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        if e.file_type()?.is_dir() {
            make_writable(&e.path())?;
        }
    }
    Ok(())
}

/// The name an entry of the image cache has while it is removed.
const REMOVED: &str = "removed";

/// Removes entry `p` of the image cache, unless it was used since the scan.
///
/// It is moved away in one step, under the lock its pull takes, and only then
/// deleted: a cleanup that dies or fails halfway leaves nothing that looks
/// whole. A pull that finds it in the cache takes no lock; it marks it used
/// and then looks whether it is still there. So the mark is read again once
/// it is moved: either this sees the mark, and puts it back, or the pull sees
/// it gone.
fn remove_image(scanner: &Scanner, item: &Item, p: &Path) -> Result<(), String> {
    let used = || Err("used since the scan".to_string());
    if !p.exists() {
        return Ok(());
    }
    if last_used(p).map(unix) != item.last_used {
        return used();
    }
    let is_disk = item.kind == "containerdisk";
    let name = p.file_name().unwrap_or_default().to_string_lossy();
    // The lock of its pull, what makes it an image, and where that goes.
    let (lock, whole, aside) = match item.kind.as_str() {
        "containerdisk" => (
            p.join(".lock"),
            p.join("disk.qcow2"),
            p.join(format!("disk.{REMOVED}")),
        ),
        "rootfs" => (
            p.with_file_name(format!(".{name}.lock")),
            p.to_path_buf(),
            p.with_file_name(format!(".{name}.{REMOVED}")),
        ),
        _ => (
            p.with_extension("partial.lock"),
            p.to_path_buf(),
            p.with_extension(REMOVED),
        ),
    };
    let held = CacheLock::try_acquire(&lock, LOCK_STALE).map_err(|e| e.to_string())?;
    let Some(held) = held else {
        return Err("being pulled".into());
    };
    if is_disk && scanner.may_back_a_vm(p) {
        return used();
    }
    // Left by a cleanup that died: moved again, it would only get a new name.
    let moved = whole != aside && !name.ends_with(&format!(".{REMOVED}")) && whole.exists();
    if moved {
        delete(&aside).map_err(|e| e.to_string())?;
        std::fs::rename(&whole, &aside).map_err(|e| e.to_string())?;
        // A folder's own time changed with what is in it: its mark counts.
        let marked = if is_disk { p } else { &aside };
        let mark = match marked.is_dir() {
            true => marked.join(LAST_USED),
            false => marked.to_path_buf(),
        };
        let mark = std::fs::metadata(mark).and_then(|m| m.modified());
        if mark.is_ok_and(|t| Some(unix(t)) != item.last_used) {
            std::fs::rename(&aside, &whole).map_err(|e| e.to_string())?;
            return used();
        }
    }
    if is_disk {
        for e in std::fs::read_dir(p).map_err(|e| e.to_string())?.flatten() {
            if e.path() != lock {
                delete(&e.path()).map_err(|e| e.to_string())?;
            }
        }
        // The lock goes first, and the folder only when it is empty: another
        // pull may start here meanwhile.
        drop(held);
        let _ = std::fs::remove_dir(p);
    } else {
        delete(if moved { &aside } else { &whole }).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Removes a file or folder of the SDK's outside the image cache, unless it
/// was used since the scan.
fn remove_path(scanner: &Scanner, item: &Item, p: &Path) -> Result<(), String> {
    if item.kind == "build-output" && builds(p) {
        return Err("being built".into());
    }
    if p.exists() && last_used(p).map(unix) != item.last_used {
        return Err("used since the scan".into());
    }
    if item.kind == "build-output" && scanner.may_back_a_vm(p) {
        return Err("used since the scan".into());
    }
    delete(p).map_err(|e| e.to_string())
}

/// Whether the SDK's record of the pulled image `target` (its reference, or
/// its id once the reference moved on) is still as `item` was scanned. A
/// create marks an image it found there used long before it has a container
/// that would make the engine refuse.
fn pull_unused(ledger: &PullLedger, item: &Item, target: &str) -> bool {
    ledger
        .records()
        .iter()
        .filter(|r| r.reference == target || r.image_id == target)
        .any(|r| r.last_used.map(unix).or(item.created) == item.last_used)
}

/// Whether the Lume base `name` is still as unused as `item` was scanned: a
/// create marks a base it found there used, clones it and records the clone.
async fn lume_base_unused(
    lume: &dyn LumeApi,
    owned: &OwnedVms,
    item: &Item,
    name: &str,
) -> Result<bool, String> {
    let vms = lume.vms().await?;
    let clones = owned.list().into_iter().any(|r| {
        let from = |source: &str| match r.kind {
            OwnedKind::Base => false,
            OwnedKind::Checkpoint => source == name,
            // A warm state is kept for the Spaces of its base.
            OwnedKind::Instance => {
                source == name || warm_vm_names(source).iter().any(|warm| warm == name)
            }
        };
        r.source.as_deref().is_some_and(from) && vms.iter().any(|v| v.name == r.name)
    });
    let busy = vms.iter().any(|v| v.name == name && v.status != "stopped");
    // Read last, right before the base goes.
    let record = owned.get(name);
    let marked = record.is_none_or(|r| r.last_used.map(unix) != item.last_used);
    Ok(!clones && !busy && !marked)
}

async fn remove(scanner: &Scanner, item: &Item, layers: &mut Option<Swept>) -> Result<(), String> {
    match &item.target {
        Target::None => Err("not removable".into()),
        Target::QemuLayer(p) => {
            let swept = layers.get_or_insert_with(|| {
                scanner
                    .qemu()
                    .remove_unused_layers()
                    .map_err(|e| e.to_string())
            });
            layer_removed(swept, p)
        }
        Target::QemuGolden(p) => scanner.qemu().drop_golden_dir(p).map_err(|e| e.to_string()),
        Target::Record(p) => delete(p).map_err(|e| e.to_string()),
        Target::Path(p) if p.starts_with(scanner.layout().images()) => {
            let removed = remove_image(scanner, item, p);
            // A removed image directory: drop the refs that named it.
            if !p.exists() && (item.kind == "containerdisk" || item.kind == "rootfs") {
                drop_refs(scanner, p);
            }
            removed
        }
        Target::Path(p) => remove_path(scanner, item, p),
        Target::DockerImage(r) | Target::DesktopImage(r) => {
            let (engine, ledger) =
                scanner.image_source(matches!(item.target, Target::DesktopImage(_)));
            let engine = engine.ok_or("container engine not reachable")?;
            if item.kind == "pulled-image" && !pull_unused(&ledger, item, r) {
                return Err("used since the scan".into());
            }
            engine.remove_image(r).await?;
            if item.kind == "pulled-image" {
                ledger.forget(r);
            }
            Ok(())
        }
        Target::DockerVolume(v) => {
            let d = scanner.docker().ok_or("container engine not reachable")?;
            d.remove_volume(v).await
        }
        Target::LumeVm(name) => {
            let l = scanner.lume().ok_or("lume serve not running")?;
            let owned = OwnedVms::new(scanner.layout().lume_owned());
            if !lume_base_unused(l.as_ref(), &owned, item, name).await? {
                return Err("used since the scan".into());
            }
            l.delete(name).await?;
            owned.forget(name);
            let dir = scanner.layout().lume().join(name);
            if dir.exists() {
                let _ = std::fs::remove_dir_all(dir);
            }
            Ok(())
        }
    }
}

fn drop_refs(scanner: &Scanner, dir: &Path) {
    let Some(hex) = dir.file_name().map(|n| n.to_string_lossy().into_owned()) else {
        return;
    };
    let refs = scanner.layout().images().join("refs");
    let Ok(rd) = std::fs::read_dir(&refs) else {
        return;
    };
    for e in rd.flatten() {
        let hit = std::fs::read(e.path())
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|v| v.get("digest")?.as_str().map(|d| d.ends_with(&hex)))
            .unwrap_or(false);
        if hit {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Scans, plans and (unless `dry_run`) removes. Takes the GC lock; when
/// another process holds it, returns a skipped report.
pub async fn collect(scanner: &Scanner, opts: GcOptions) -> GcReport {
    let _lock = if opts.dry_run {
        None
    } else {
        match CacheLock::try_acquire(&scanner.layout().gc_lock(), STALE_LOCK) {
            Ok(Some(l)) => Some(l),
            Ok(None) => return GcReport::skipped("another cua cache cleanup is running"),
            Err(e) => return GcReport::skipped(format!("the cache cleanup lock: {e}")),
        }
    };
    let mut report = scanner.scan_at(opts.now).await;
    if let Some(b) = opts.budget {
        report.budget_bytes = b.resolve(
            report.space.map(|s| s.available).unwrap_or(u64::MAX / 4),
            report.cache_bytes,
        );
    }
    let planned = plan_with(
        &report,
        report.budget_bytes,
        opts.all,
        opts.now,
        opts.grace,
        &current_pins(),
    );
    let kept_bases: Vec<KeptBase> = planned
        .kept
        .iter()
        .map(|(n, why)| {
            let i = &report.items[*n];
            KeptBase {
                name: i.name.clone(),
                kind: i.kind.clone(),
                bytes: i.bytes,
                why: why.clone(),
            }
        })
        .collect();
    if !opts.dry_run && !kept_bases.is_empty() {
        // One line per run: which bases stayed over budget and why.
        let kept = kept_bases
            .iter()
            .map(|k| format!("{} ({}, {})", k.name, format_size(k.bytes), k.why))
            .collect::<Vec<_>>()
            .join("; ");
        tracing::info!(policy = ?BASE_POLICY, kept, "cache cleanup kept base images over budget");
    }
    let planned = planned.remove;
    let kept_referenced = report
        .items
        .iter()
        .filter(|i| i.category.is_cache() && i.evictable && !i.referenced_by.is_empty())
        .count();
    let mut removed = Vec::new();
    let mut layers = None;
    let mut freed = 0u64;
    let mut cache_freed = 0u64;
    for (n, reason) in planned {
        let item = report.items[n].clone();
        let error = if opts.dry_run {
            None
        } else {
            remove(scanner, &item, &mut layers).await.err()
        };
        if error.is_none() {
            if !opts.dry_run {
                tracing::info!(
                    item = %item.name,
                    kind = %item.kind,
                    location = %item.location,
                    reason,
                    bytes = %format_size(item.bytes),
                    "cache cleanup removed"
                );
            }
            freed = freed.saturating_add(item.bytes);
            if item.category.is_cache() {
                cache_freed = cache_freed.saturating_add(item.bytes);
            }
        } else {
            tracing::warn!(item = %item.name, error = ?error, "cache cleanup could not remove an entry");
        }
        removed.push(Removed {
            item,
            reason: reason.into(),
            error,
        });
    }
    if !opts.dry_run && freed > 0 {
        tracing::info!(freed = %format_size(freed), "cua cache cleanup");
    }
    GcReport {
        before: report.cache_bytes,
        after: report.cache_bytes.saturating_sub(cache_freed),
        freed,
        budget: report.budget_bytes,
        removed,
        kept_referenced,
        kept_bases,
        dry_run: opts.dry_run,
        notes: report.notes,
        skipped: None,
    }
}

/// The automatic collection after pulls and builds and on daemon idle:
/// budget eviction with the long grace period, at most every 30 s, unless
/// `auto_gc` is off or the budget is `off`. Never fails the caller.
pub async fn auto_gc(reason: &str) -> Option<GcReport> {
    let config = CacheConfig::load();
    if !config.auto_gc {
        return None;
    }
    let layout = crate::Layout::default();
    let stamp = layout.gc_stamp();
    let recent = std::fs::metadata(&stamp)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|a| a < AUTO_MIN_INTERVAL);
    if recent {
        return None;
    }
    let _ = std::fs::create_dir_all(layout.home());
    let _ = std::fs::write(&stamp, reason.as_bytes());
    let scanner = Scanner::system(layout).await;
    let budget_off = config.budget == Budget::Off;
    let r = collect(
        &scanner,
        GcOptions {
            all: false,
            dry_run: false,
            // Orphans still go when the budget is off.
            budget: budget_off.then_some(Budget::Off),
            grace: AUTO_GRACE,
            now: SystemTime::now(),
        },
    )
    .await;
    if r.freed > 0 {
        tracing::info!(reason, freed = %format_size(r.freed), removed = r.removed.len(), "automatic cache cleanup");
    }
    Some(r)
}

#[cfg(test)]
mod tests {
    use super::{Pin, pinned_by};

    #[test]
    fn a_reference_names_a_pin_by_digest_or_by_tag() {
        let pins = [
            Pin {
                reference: "ghcr.io/trycua/macos:26".into(),
                digest: Some("sha256:d6".into()),
            },
            Pin {
                reference: "ghcr.io/trycua/linux:24.04".into(),
                digest: None,
            },
        ];
        let hit = |r: &str| pinned_by(r, &pins).map(|p| p.reference.as_str());
        assert_eq!(
            hit("ghcr.io/trycua/macos:26"),
            Some("ghcr.io/trycua/macos:26")
        );
        assert_eq!(
            hit("ghcr.io/trycua/macos:26@sha256:d6"),
            Some("ghcr.io/trycua/macos:26")
        );
        assert_eq!(
            hit("ghcr.io/trycua/macos@sha256:d6"),
            Some("ghcr.io/trycua/macos:26")
        );
        // An older digest of the same tag is superseded.
        assert_eq!(hit("ghcr.io/trycua/macos:26@sha256:00"), None);
        assert_eq!(hit("ghcr.io/trycua/macos:15"), None);
        assert_eq!(
            hit("ghcr.io/trycua/linux:24.04@sha256:ab"),
            Some("ghcr.io/trycua/linux:24.04")
        );
    }

    /// What a scan called unused is judged again, under the lock, when it is
    /// removed.
    #[tokio::test]
    async fn a_layer_taken_into_use_after_the_scan_stays() {
        use crate::scan::{Scanner, Target};
        let d = tempfile::tempdir().unwrap();
        let layout = crate::Layout::new(d.path());
        let layer = layout.qemu().join("_layers/l.qcow2");
        let vm = layout.qemu().join("dev");
        std::fs::create_dir_all(layer.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&vm).unwrap();
        crate::qcow2::write_header(&layer, None).unwrap();
        let s = Scanner::new(layout.clone(), Default::default(), None, None);
        let item = s
            .scan()
            .await
            .items
            .into_iter()
            .find(|i| i.kind == "qemu-layer")
            .unwrap();
        assert!(item.orphan && item.target == Target::QemuLayer(layer.clone()));

        let lock = std::fs::File::create(layout.qemu().join("_golden.lock")).unwrap();
        lock.lock_shared().unwrap();
        let busy = super::remove(&s, &item, &mut None).await.unwrap_err();
        assert!(busy.contains("being created"), "{busy}");
        lock.unlock().unwrap();

        let disk = vm.join("disk.qcow2");
        crate::qcow2::write_header(&disk, Some(&layer)).unwrap();
        let state = serde_json::json!({
            "name": "dev", "kind": "instance", "arch": "aarch64", "os": "linux",
            "disk": disk, "disk_format": "qcow2", "firmware": {"type": "bios"},
            "cpus": 2, "memory_mb": 2048, "created_at": 0,
        });
        std::fs::write(vm.join("state.json"), state.to_string()).unwrap();
        let used = super::remove(&s, &item, &mut None).await.unwrap_err();
        assert!(used.contains("in use"), "{used}");
        assert!(layer.exists());
    }

    fn scanner(home: &std::path::Path) -> crate::scan::Scanner {
        crate::scan::Scanner::new(crate::Layout::new(home), Default::default(), None, None)
    }

    async fn scanned(s: &crate::scan::Scanner, kind: &str) -> crate::scan::Item {
        let items = s.scan().await.items;
        items.into_iter().find(|i| i.kind == kind).unwrap()
    }

    fn long_ago() -> std::time::SystemTime {
        std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 86_400)
    }

    /// A collection removes for minutes after its scan. An image that a pull
    /// or a VM took from the cache meanwhile was deleted from under it.
    #[tokio::test]
    async fn an_image_used_after_the_scan_stays() {
        use cua_vmm::disk::{mark_used, mark_used_at};
        let d = tempfile::tempdir().unwrap();
        let s = scanner(d.path());
        let images = s.layout().images();
        let disk = images.join("disks/aaa");
        let rootfs = images.join("rootfs/bbb");
        let blob = images.join("blobs/sha256/ccc");
        for dir in [&disk, &rootfs, blob.parent().unwrap()] {
            std::fs::create_dir_all(dir).unwrap();
        }
        crate::qcow2::write_header(&disk.join("disk.qcow2"), None).unwrap();
        std::fs::write(rootfs.join(".complete"), b"").unwrap();
        std::fs::write(&blob, b"layer").unwrap();
        let mut left = vec![];
        for (kind, p) in [
            ("containerdisk", &disk),
            ("rootfs", &rootfs),
            ("blob", &blob),
        ] {
            mark_used_at(p, long_ago());
            let item = scanned(&s, kind).await;
            mark_used(p);
            let used = super::remove(&s, &item, &mut None).await;
            if used.is_ok() || !p.exists() {
                left.push(kind);
            }
        }
        assert!(left.is_empty(), "removed: {left:?}");
        assert!(disk.join("disk.qcow2").exists());
        assert!(rootfs.join(".complete").exists());

        // One a pull is at work on.
        mark_used_at(&rootfs, long_ago());
        let item = scanned(&s, "rootfs").await;
        let lock = images.join("rootfs/.bbb.lock");
        let pull = cua_image::cache::CacheLock::try_acquire(&lock, cua_image::cache::LOCK_STALE);
        let busy = super::remove(&s, &item, &mut None).await.unwrap_err();
        assert!(busy.contains("being pulled"), "{busy}");
        drop(pull);

        // A VM made on the disk, though nothing marked that.
        mark_used_at(&disk, long_ago());
        let item = scanned(&s, "containerdisk").await;
        let vm = s.layout().qemu().join("dev");
        std::fs::create_dir_all(&vm).unwrap();
        let overlay = vm.join("disk.qcow2");
        crate::qcow2::write_header(&overlay, Some(&disk.join("disk.qcow2"))).unwrap();
        let state = serde_json::json!({
            "name": "dev", "kind": "instance", "arch": "aarch64", "os": "linux",
            "disk": overlay, "disk_format": "qcow2", "firmware": {"type": "bios"},
            "cpus": 2, "memory_mb": 2048, "created_at": 0,
        });
        std::fs::write(vm.join("state.json"), state.to_string()).unwrap();
        assert!(super::remove(&s, &item, &mut None).await.is_err());
        assert!(disk.join("disk.qcow2").exists());

        // Unused, each goes, and leaves nothing behind.
        std::fs::remove_dir_all(&vm).unwrap();
        for (kind, p) in [
            ("containerdisk", &disk),
            ("rootfs", &rootfs),
            ("blob", &blob),
        ] {
            mark_used_at(p, long_ago());
            let item = scanned(&s, kind).await;
            super::remove(&s, &item, &mut None).await.unwrap();
            let rest = std::fs::read_dir(p.parent().unwrap()).unwrap().count();
            assert_eq!(rest, 0, "{kind}");
        }
    }

    #[derive(Default)]
    struct Vms(std::sync::Mutex<Vec<crate::lume::LumeVm>>);

    impl Vms {
        fn add(&self, name: &str) {
            self.0.lock().unwrap().push(crate::lume::LumeVm {
                name: name.into(),
                status: "stopped".into(),
                allocated: 1,
            });
        }
        fn has(&self, name: &str) -> bool {
            self.0.lock().unwrap().iter().any(|v| v.name == name)
        }
    }

    #[async_trait::async_trait]
    impl crate::lume::LumeApi for Vms {
        async fn vms(&self) -> Result<Vec<crate::lume::LumeVm>, String> {
            Ok(self.0.lock().unwrap().clone())
        }
        async fn delete(&self, name: &str) -> Result<(), String> {
            self.0.lock().unwrap().retain(|v| v.name != name);
            Ok(())
        }
    }

    /// As [`an_image_used_after_the_scan_stays`], for a build output. A create
    /// makes the VM's disk first and its state last; from the disk on, what is
    /// under it is in use.
    #[tokio::test]
    async fn a_build_output_used_after_the_scan_stays() {
        let d = tempfile::tempdir().unwrap();
        let s = scanner(d.path());
        let out = s.layout().build().join("out-1");
        std::fs::create_dir_all(&out).unwrap();
        let disk = out.join("disk-arm64.qcow2");
        crate::qcow2::write_header(&disk, None).unwrap();
        cua_vmm::disk::mark_used_at(&out, long_ago());
        let item = scanned(&s, "build-output").await;

        let vm = s.layout().qemu().join("dev");
        std::fs::create_dir_all(&vm).unwrap();
        let overlay = vm.join("disk.qcow2");
        crate::qcow2::write_header(&overlay, Some(&disk)).unwrap();
        let used = super::remove(&s, &item, &mut None).await;
        assert!(used.is_err() && disk.exists(), "being created: {used:?}");
        assert_eq!(scanned(&s, "build-output").await.referenced_by, ["dev"]);

        let state = serde_json::json!({
            "name": "dev", "kind": "instance", "arch": "aarch64", "os": "linux",
            "disk": overlay, "disk_format": "qcow2", "firmware": {"type": "bios"},
            "cpus": 2, "memory_mb": 2048, "created_at": 0,
        });
        std::fs::write(vm.join("state.json"), state.to_string()).unwrap();
        let used = super::remove(&s, &item, &mut None).await;
        assert!(used.is_err() && disk.exists(), "created: {used:?}");

        std::fs::remove_dir_all(&vm).unwrap();
        super::remove(&s, &item, &mut None).await.unwrap();
        assert!(!out.exists());
    }

    /// As [`an_image_used_after_the_scan_stays`], for a macOS base: a create
    /// that found it there marks it used, then clones it.
    #[tokio::test]
    async fn a_lume_base_used_after_the_scan_stays() {
        use super::{OwnedKind, OwnedVms, warm_vm_names};
        let d = tempfile::tempdir().unwrap();
        let layout = crate::Layout::new(d.path());
        let owned = OwnedVms::new(layout.lume_owned());
        let vms = std::sync::Arc::new(Vms::default());
        let s = crate::scan::Scanner::new(layout, Default::default(), None, Some(vms.clone()));
        let base = "cua-base-aaa";
        let [warm, _] = warm_vm_names(base);
        let age = |name: &str| {
            let record = owned.dir().join(format!("{name}.json"));
            cua_vmm::disk::mark_used_at(&record, long_ago());
        };
        for name in [base, &warm] {
            vms.add(name);
            owned.mark(name, OwnedKind::Base, Some("ghcr.io/trycua/macos:26"));
            age(name);
        }
        let items = s.scan().await.items;
        let item = |name: &str| items.iter().find(|i| i.name == name).unwrap();

        // Being cloned: marked, and no clone to see yet.
        owned.touch(base);
        let used = super::remove(&s, item(base), &mut None).await;
        assert!(used.is_err() && vms.has(base), "{used:?}");

        // Cloned, though nothing marked it. The warm state is kept for it too.
        age(base);
        owned.mark("dev", OwnedKind::Instance, Some(base));
        vms.add("dev");
        for name in [base, &warm] {
            let used = super::remove(&s, item(name), &mut None).await;
            assert!(used.is_err() && vms.has(name), "{name}: {used:?}");
            assert!(owned.owns(name));
        }

        // The clone is gone (its record may stay): nothing uses them.
        vms.0.lock().unwrap().retain(|v| v.name != "dev");
        for name in [base, &warm] {
            super::remove(&s, item(name), &mut None).await.unwrap();
            assert!(!vms.has(name) && !owned.owns(name));
        }
    }

    struct Engine(std::sync::Mutex<Vec<crate::docker::DockerImage>>);

    #[async_trait::async_trait]
    impl crate::docker::DockerApi for Engine {
        async fn images(&self) -> Result<Vec<crate::docker::DockerImage>, String> {
            Ok(self.0.lock().unwrap().clone())
        }
        async fn containers(&self) -> Result<Vec<crate::docker::DockerContainer>, String> {
            Ok(vec![])
        }
        async fn managed_volumes(&self) -> Result<Vec<crate::docker::DockerVolume>, String> {
            Ok(vec![])
        }
        async fn remove_image(&self, reference: &str) -> Result<(), String> {
            let named = |i: &crate::docker::DockerImage| i.tags.iter().any(|t| t == reference);
            self.0.lock().unwrap().retain(|i| !named(i));
            Ok(())
        }
        async fn remove_volume(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
    }

    /// The same for an image in the container engine: a create that found it
    /// there marks it used, and has no container of it until later.
    #[tokio::test]
    async fn a_pulled_image_used_after_the_scan_stays() {
        let d = tempfile::tempdir().unwrap();
        let layout = crate::Layout::new(d.path());
        let ledger = super::PullLedger::new(layout.docker_pulls());
        let reference = "alpine:3.20";
        ledger.record(reference, "sha256:a");
        cua_vmm::disk::mark_used_at(&ledger.file(reference), long_ago());
        let engine = std::sync::Arc::new(Engine(std::sync::Mutex::new(vec![
            crate::docker::DockerImage {
                id: "sha256:a".into(),
                tags: vec![reference.into()],
                size: 1,
                ..Default::default()
            },
        ])));
        let s = crate::scan::Scanner::new(layout, Default::default(), Some(engine.clone()), None);
        let item = scanned(&s, "pulled-image").await;
        ledger.touch(reference);
        let used = super::remove(&s, &item, &mut None).await;
        assert!(used.is_err(), "{used:?}");
        assert_eq!(engine.0.lock().unwrap().len(), 1);
        assert_eq!(ledger.records().len(), 1);

        let item = scanned(&s, "pulled-image").await;
        super::remove(&s, &item, &mut None).await.unwrap();
        assert!(engine.0.lock().unwrap().is_empty() && ledger.records().is_empty());
    }

    /// A removal that stopped halfway left a rootfs without some of its files
    /// that still said it was complete: the next pull handed that out.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_rootfs_goes_whole_though_a_folder_in_it_is_read_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let d = tempfile::tempdir().unwrap();
        let s = scanner(d.path());
        let rootfs = s.layout().images().join("rootfs/bbb");
        let locked = rootfs.join("usr/bin");
        std::fs::create_dir_all(&locked).unwrap();
        for f in [locked.join("tool"), rootfs.join(".complete")] {
            std::fs::write(f, b"").unwrap();
        }
        cua_vmm::disk::mark_used_at(&rootfs, long_ago());
        let mode = std::fs::Permissions::from_mode(0o555);
        std::fs::set_permissions(&locked, mode).unwrap();
        let item = scanned(&s, "rootfs").await;
        let r = super::remove(&s, &item, &mut None).await;
        assert!(r.is_ok() && !rootfs.exists(), "{r:?}");
    }

    /// A build puts nothing in its output folder for as long as its steps
    /// take, so the folder looked unused and was deleted.
    #[tokio::test]
    async fn the_output_of_a_running_build_stays() {
        let d = tempfile::tempdir().unwrap();
        let s = scanner(d.path());
        let out = s.layout().build().join("out-1");
        std::fs::create_dir_all(&out).unwrap();
        cua_vmm::disk::mark_used_at(&out, long_ago());
        let before = scanned(&s, "build-output").await;
        let lock = cua_image::cache::CacheLock::try_acquire(
            &out.join(".lock"),
            cua_image::cache::LOCK_STALE,
        );
        assert!(scanned(&s, "build-output").await.in_progress);
        assert!(super::remove(&s, &before, &mut None).await.is_err());
        assert!(out.exists());
        drop(lock);
        super::remove(&s, &before, &mut None).await.unwrap();
        assert!(!out.exists());
    }

    #[test]
    fn the_newest_prepared_warm_pool_filesystems_survive_a_small_budget() {
        use super::{KeepReason, kept_bases};
        use crate::scan::{Category, Item, Report};
        let item = |name: &str, created: u64| Item {
            category: Category::DockerImages,
            kind: "prepared".into(),
            name: name.into(),
            bytes: 6 << 30,
            created: Some(created),
            evictable: true,
            ..Default::default()
        };
        let report = Report {
            home: Default::default(),
            space: None,
            budget: "auto".into(),
            budget_bytes: Some(8 << 30),
            cache_bytes: 18 << 30,
            items: vec![item("old", 1), item("mid", 2), item("new", 3)],
            notes: vec![],
        };
        let kept = kept_bases(&report, &[]);
        assert_eq!(kept.get(&2), Some(&KeepReason::LatestPrepared));
        assert_eq!(kept.get(&1), Some(&KeepReason::LatestPrepared));
        assert!(!kept.contains_key(&0), "the oldest is still evictable");
    }
}
