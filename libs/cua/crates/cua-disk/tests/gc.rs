//! Accounting and garbage collection against a temp cua home, a fake
//! container engine and a fake Lume, with a fake clock (explicit `now` and
//! explicit last-used times). Nothing here touches the host's engine, Lume or
//! real cua home.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use cua_disk::docker::{DockerApi, DockerContainer, DockerImage, DockerVolume};
use cua_disk::lume::{LumeApi, LumeVm};
use cua_disk::{Budget, CacheConfig, Category, GcOptions, Layout, Scanner, collect, plan};
use cua_vmm::disk::{GIB, mark_used_at};

const MIB: u64 = 1 << 20;

fn t(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}

/// "Now" for every test: day 20 000 since the epoch.
fn now() -> SystemTime {
    t(20_000 * 86_400)
}

fn days_ago(d: u64) -> SystemTime {
    now() - Duration::from_secs(d * 86_400)
}

/// A cached containerDisk of `mib` MiB last used at `used`.
fn cached_disk(l: &Layout, hex: &str, mib: u64, used: SystemTime) -> PathBuf {
    let dir = l.images().join("disks").join(hex);
    std::fs::create_dir_all(&dir).unwrap();
    let disk = dir.join("disk.qcow2");
    cua_disk::qcow2::write_header(&disk, None).unwrap();
    let f = std::fs::OpenOptions::new()
        .append(true)
        .open(&disk)
        .unwrap();
    // Real blocks, so allocated sizes are what they claim.
    use std::io::Write;
    let mut w = std::io::BufWriter::new(f);
    let chunk = vec![7u8; MIB as usize];
    for _ in 0..mib {
        w.write_all(&chunk).unwrap();
    }
    w.flush().unwrap();
    drop(w);
    mark_used_at(&dir, used);
    let refs = l.images().join("refs");
    std::fs::create_dir_all(&refs).unwrap();
    std::fs::write(
        refs.join(format!("{hex}.json")),
        format!(r#"{{"reference":"ghcr.io/x/{hex}:1","digest":"sha256:{hex}"}}"#),
    )
    .unwrap();
    dir
}

/// A stopped QEMU sandbox whose overlay is backed by `backing`.
fn qemu_sandbox(l: &Layout, name: &str, backing: &Path) {
    let dir = l.qemu().join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let disk = dir.join("disk.qcow2");
    cua_disk::qcow2::write_header(&disk, Some(backing)).unwrap();
    let st = cua_vmm::qemu::QemuState {
        name: name.into(),
        kind: cua_vmm::qemu::EntryKind::Instance,
        arch: cua_vmm::Arch::Aarch64,
        os: cua_vmm::GuestOs::Linux,
        disk,
        disk_format: "qcow2".into(),
        install_iso: None,
        seed_iso: None,
        firmware: cua_vmm::qemu::Firmware::Bios,
        cpus: 2,
        memory_mb: 2048,
        ports: Default::default(),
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
        source: None,
        created_at: 1,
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
    std::fs::write(dir.join("state.json"), serde_json::to_vec(&st).unwrap()).unwrap();
}

fn config(budget: Budget) -> CacheConfig {
    CacheConfig {
        budget,
        ..CacheConfig::default()
    }
}

fn opts(budget: Option<Budget>, all: bool, dry_run: bool) -> GcOptions {
    GcOptions {
        all,
        dry_run,
        budget,
        grace: Duration::from_secs(600),
        now: now(),
    }
}

#[tokio::test]
async fn lru_evicts_oldest_unreferenced_until_under_budget() {
    let d = tempfile::tempdir().unwrap();
    let l = Layout::new(d.path());
    let used = cached_disk(&l, "aaa", 3, days_ago(30)); // oldest, but referenced
    let old = cached_disk(&l, "bbb", 3, days_ago(20));
    let mid = cached_disk(&l, "ccc", 3, days_ago(10));
    let new = cached_disk(&l, "ddd", 3, days_ago(1));
    // Used within the grace period: stays even though over budget.
    let fresh = cached_disk(&l, "eee", 3, now() - Duration::from_secs(60));
    qemu_sandbox(&l, "box", &used.join("disk.qcow2"));

    let s = Scanner::new(l.clone(), config(Budget::Bytes(7 * MIB)), None, None);
    let r = s.scan_at(now()).await;
    let disks: Vec<_> = r
        .items
        .iter()
        .filter(|i| i.kind == "containerdisk")
        .collect();
    assert_eq!(disks.len(), 5);
    let a = disks.iter().find(|i| i.location.ends_with("aaa")).unwrap();
    assert_eq!(a.referenced_by, vec!["box".to_string()]);
    assert!(r.cache_bytes >= 15 * MIB);
    // The sandbox itself is accounted, not evictable.
    let sb = r.items.iter().find(|i| i.name == "box").unwrap();
    assert_eq!(sb.category, Category::Sandboxes);
    assert!(!sb.evictable);

    // Plan only (pure): oldest unreferenced first until <= 7 MiB.
    let p = plan(&r, r.budget_bytes, false, now(), Duration::from_secs(600));
    let names: Vec<&str> = p
        .iter()
        .map(|(n, _)| r.items[*n].location.as_str())
        .collect();
    // 15 MiB -> 12 -> 9 -> 6: three evictions, oldest first.
    assert_eq!(names.len(), 3, "{names:?}");
    assert!(
        names[0].ends_with("bbb") && names[1].ends_with("ccc") && names[2].ends_with("ddd"),
        "{names:?}"
    );
    assert!(
        !names
            .iter()
            .any(|n| n.ends_with("aaa") || n.ends_with("eee"))
    );

    let g = collect(&s, opts(None, false, false)).await;
    assert!(g.skipped.is_none());
    assert!(!old.exists() && !mid.exists());
    assert!(used.exists(), "referenced by a stopped sandbox");
    assert!(fresh.exists(), "inside the grace period");
    assert!(g.after <= g.before - 6 * MIB);
    assert_eq!(g.kept_referenced, 1);
    // Refs of evicted images are gone too.
    assert!(!l.images().join("refs/bbb.json").exists());
    assert!(l.images().join("refs/aaa.json").exists());
    assert!(!new.exists());
    let r2 = s.scan_at(now()).await;
    assert!(r2.cache_bytes <= 7 * MIB, "{}", r2.cache_bytes);
    // Under budget now: a second run removes nothing.
    assert!(
        collect(&s, opts(None, false, false))
            .await
            .removed
            .is_empty()
    );
}

#[tokio::test]
async fn all_evicts_every_eligible_entry_and_dry_run_touches_nothing() {
    let d = tempfile::tempdir().unwrap();
    let l = Layout::new(d.path());
    let used = cached_disk(&l, "aaa", 1, days_ago(30));
    let a = cached_disk(&l, "bbb", 1, days_ago(2));
    let b = cached_disk(&l, "ccc", 1, days_ago(3));
    qemu_sandbox(&l, "keep", &used.join("disk.qcow2"));
    let s = Scanner::new(l.clone(), config(Budget::Off), None, None);

    let dry = collect(&s, opts(None, true, true)).await;
    assert_eq!(dry.removed.len(), 2);
    assert!(a.exists() && b.exists());
    // Budget off: nothing but orphans without --all.
    let none = collect(&s, opts(None, false, false)).await;
    assert!(none.removed.is_empty());
    let all = collect(&s, opts(None, true, false)).await;
    assert_eq!(all.removed.len(), 2);
    assert!(!a.exists() && !b.exists() && used.exists());
    assert!(l.qemu().join("keep").exists());
}

#[tokio::test]
async fn orphans_go_and_in_progress_downloads_stay() {
    let d = tempfile::tempdir().unwrap();
    let l = Layout::new(d.path());
    let blobs = l.images().join("blobs/sha256");
    std::fs::create_dir_all(&blobs).unwrap();
    let stale = blobs.join("aa.partial");
    let live = blobs.join("bb.partial");
    std::fs::write(&stale, vec![0u8; 4096]).unwrap();
    std::fs::write(&live, vec![0u8; 4096]).unwrap();
    mark_used_at(&stale, days_ago(3));
    mark_used_at(&live, now() - Duration::from_secs(5));
    // An extraction another process holds the lock for.
    let locked = l.images().join("disks/fff");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::write(locked.join(".lock"), b"").unwrap();
    mark_used_at(&locked, days_ago(9));
    // A frozen layer no entry uses, and one a checkpoint uses.
    let layers = l.qemu().join("_layers");
    std::fs::create_dir_all(&layers).unwrap();
    let orphan_layer = layers.join("gone-1.qcow2");
    let kept_layer = layers.join("ck-1.qcow2");
    cua_disk::qcow2::write_header(&orphan_layer, None).unwrap();
    cua_disk::qcow2::write_header(&kept_layer, None).unwrap();
    qemu_sandbox(&l, "forked", &kept_layer);

    let s = Scanner::new(l.clone(), config(Budget::Off), None, None);
    let g = collect(&s, opts(None, false, false)).await;
    let reasons: Vec<&str> = g.removed.iter().map(|r| r.reason.as_str()).collect();
    assert!(reasons.iter().all(|r| *r == "orphan"), "{reasons:?}");
    assert!(!stale.exists() && live.exists());
    assert!(locked.exists());
    assert!(!orphan_layer.exists() && kept_layer.exists());
    // Even --all leaves a locked extraction and a live download alone.
    collect(&s, opts(None, true, false)).await;
    assert!(locked.exists() && live.exists());
}

/// A golden snapshot, a layer in use, one nothing uses.
fn vm_disks(l: &Layout) -> (PathBuf, PathBuf, PathBuf) {
    let golden = l.qemu().join("_golden/key");
    let layers = l.qemu().join("_layers");
    std::fs::create_dir_all(&golden).unwrap();
    std::fs::create_dir_all(&layers).unwrap();
    let used = layers.join("used.qcow2");
    let unused = layers.join("unused.qcow2");
    for disk in [&golden.join("disk.qcow2"), &used, &unused] {
        cua_disk::qcow2::write_header(disk, None).unwrap();
        mark_used_at(disk, days_ago(30));
    }
    mark_used_at(&golden, days_ago(30));
    (golden, used, unused)
}

/// What an entry that cannot be read needs is unknown: nothing its disk may
/// sit on is reported as reclaimable, or removed.
#[tokio::test]
async fn an_unreadable_vm_keeps_every_layer_golden_and_cached_disk() {
    let d = tempfile::tempdir().unwrap();
    let l = Layout::new(d.path());
    let (golden, used, unused) = vm_disks(&l);
    let cached = cached_disk(&l, "aaa", 1, days_ago(30));
    qemu_sandbox(&l, "on-layer", &used);
    qemu_sandbox(&l, "on-cached", &cached.join("disk.qcow2"));
    qemu_sandbox(&l, "on-golden", &golden.join("disk.qcow2"));
    let s = Scanner::new(l.clone(), config(Budget::Off), None, None);
    for name in ["on-layer", "on-cached", "on-golden"] {
        let state = l.qemu().join(name).join("state.json");
        let whole = std::fs::read(&state).unwrap();
        // Of a later version: a kind of entry this one does not know.
        let mut later: serde_json::Value = serde_json::from_slice(&whole).unwrap();
        later["kind"] = "later".into();
        let later = serde_json::to_vec(&later).unwrap();
        for bad in [&whole[..whole.len() / 2], &b""[..], &later[..]] {
            std::fs::write(&state, bad).unwrap();
            let r = s.scan_at(now()).await;
            assert!(
                r.items.iter().all(|i| !i.orphan && !i.evictable),
                "{:?}",
                r.items
            );
            assert!(r.notes.iter().any(|n| n.contains("state.json")));
            for dry_run in [true, false] {
                let g = collect(&s, opts(Some(Budget::Bytes(0)), true, dry_run)).await;
                assert!(g.removed.is_empty(), "{:?}", g.removed);
                assert_eq!(g.freed, 0);
                assert!(g.notes.iter().any(|n| n.contains("layers are kept")));
            }
            assert!(golden.exists() && used.exists() && unused.exists() && cached.exists());
        }
        std::fs::write(&state, whole).unwrap();
    }
    // All readable again: only what nothing uses goes.
    let g = collect(&s, opts(Some(Budget::Bytes(0)), true, false)).await;
    assert_eq!(g.removed.len(), 1);
    assert!(g.removed[0].item.kind == "qemu-layer" && g.removed[0].error.is_none());
    assert!(golden.exists() && used.exists() && !unused.exists() && cached.exists());
}

/// Neither may the disk itself, or one under it: a cached disk it sits on
/// looked unused, and was deleted from under the VM.
#[tokio::test]
async fn a_vm_disk_that_cannot_be_followed_keeps_every_cached_disk() {
    let d = tempfile::tempdir().unwrap();
    let l = Layout::new(d.path());
    let cached = cached_disk(&l, "aaa", 1, days_ago(30));
    qemu_sandbox(&l, "dev", &cached.join("disk.qcow2"));
    let disk = l.qemu().join("dev/disk.qcow2");
    let s = Scanner::new(l.clone(), config(Budget::Off), None, None);
    let whole = std::fs::read(&disk).unwrap();
    for bad in [Some(&whole[..12]), Some(&whole[..120]), Some(&[]), None] {
        match bad {
            Some(b) => std::fs::write(&disk, b).unwrap(),
            None => std::fs::remove_file(&disk).unwrap(),
        }
        let g = collect(&s, opts(Some(Budget::Bytes(0)), true, false)).await;
        assert!(g.removed.is_empty(), "{:?}", g.removed);
        assert!(g.notes.iter().any(|n| n.contains("the disk of dev")));
        assert!(cached.join("disk.qcow2").exists());
    }
    // Snapshots taken 100 times over: as deep as a VM's chain may be.
    let mut under = cached.join("disk.qcow2");
    let layers = l.qemu().join("_layers");
    std::fs::create_dir_all(&layers).unwrap();
    for i in 0..100 {
        let layer = layers.join(format!("dev-{i}.qcow2"));
        cua_disk::qcow2::write_header(&layer, Some(&under)).unwrap();
        under = layer;
    }
    cua_disk::qcow2::write_header(&disk, Some(&under)).unwrap();
    let g = collect(&s, opts(Some(Budget::Bytes(0)), true, false)).await;
    assert!(g.removed.is_empty(), "{:?}", g.removed);
    assert_eq!(g.kept_referenced, 1);
    assert!(cached.join("disk.qcow2").exists());
}

/// Two pulls of a blob take turns by its lock file: deleted from under them,
/// a third would write the same partial file as one of them.
#[tokio::test]
async fn lock_files_are_not_cache() {
    let d = tempfile::tempdir().unwrap();
    let l = Layout::new(d.path());
    let blob = l.images().join("blobs/sha256/aa.partial.lock");
    let rootfs = l.images().join("rootfs/.bbb.lock");
    for f in [&blob, &rootfs] {
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        let file = std::fs::File::create(f).unwrap();
        file.set_modified(days_ago(9)).unwrap();
    }
    let s = Scanner::new(l.clone(), config(Budget::Off), None, None);
    let g = collect(&s, opts(Some(Budget::Bytes(0)), true, false)).await;
    assert!(g.removed.is_empty(), "{:?}", g.removed);
    assert!(blob.exists() && rootfs.exists());
}

/// What a killed pull left is reclaimed, its lock file notwithstanding, and a
/// cleanup that was killed does not stop the next.
#[tokio::test]
async fn a_killed_pull_or_cleanup_blocks_nothing() {
    let d = tempfile::tempdir().unwrap();
    let l = Layout::new(d.path());
    let killed = l.images().join("disks/ccc");
    std::fs::create_dir_all(&killed).unwrap();
    std::fs::write(killed.join("disk.partial"), [0; 4096]).unwrap();
    // Finished, but killed before it removed its lock.
    let done = cached_disk(&l, "ddd", 1, days_ago(30));
    for dir in [&killed, &done] {
        std::fs::write(dir.join(".lock"), "locked while open by pid 1").unwrap();
        mark_used_at(dir, days_ago(9));
    }
    std::fs::create_dir_all(l.gc_lock().parent().unwrap()).unwrap();
    std::fs::write(l.gc_lock(), "locked while open by pid 1").unwrap();
    let s = Scanner::new(l.clone(), config(Budget::Off), None, None);
    let g = collect(&s, opts(Some(Budget::Bytes(0)), true, false)).await;
    assert_eq!(g.skipped, None);
    assert!(!killed.exists() && !done.exists(), "{:?}", g.removed);
    assert!(!l.gc_lock().exists());
}

/// A Windows install runs in a VM of its own under `build/`: over budget, its
/// disk was deleted while it installed.
#[tokio::test]
async fn a_build_whose_vm_runs_stays() {
    let d = tempfile::tempdir().unwrap();
    let l = Layout::new(d.path());
    let base = d.path().join("base.qcow2");
    cua_disk::qcow2::write_header(&base, None).unwrap();
    qemu_sandbox(&l, "install", &base);
    let root = l.build().join("windows-qemu");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::rename(l.qemu().join("install"), root.join("install")).unwrap();
    let state = root.join("install/state.json");
    let mut st: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
    st["disk"] = serde_json::json!(root.join("install/disk.qcow2"));
    // A process that runs stands in for QEMU.
    let me = cua_vmm::process::ProcId::of(std::process::id()).unwrap();
    st["pid"] = me.pid.into();
    st["process_id"] = serde_json::to_value(&me).unwrap();
    std::fs::write(&state, st.to_string()).unwrap();
    mark_used_at(&root, days_ago(1));
    let s = Scanner::new(l.clone(), config(Budget::Off), None, None);
    let g = collect(&s, opts(Some(Budget::Bytes(0)), true, false)).await;
    assert!(g.removed.is_empty(), "{:?}", g.removed);
    // Nor can its state be read: it may run.
    std::fs::remove_file(&state).unwrap();
    std::fs::create_dir(&state).unwrap();
    let g = collect(&s, opts(Some(Budget::Bytes(0)), true, false)).await;
    assert!(g.removed.is_empty(), "{:?}", g.removed);
    std::fs::remove_dir(&state).unwrap();
    // Ended: it is a build output like any other.
    st["pid"] = serde_json::Value::Null;
    st["process_id"] = serde_json::Value::Null;
    std::fs::write(&state, st.to_string()).unwrap();
    collect(&s, opts(Some(Budget::Bytes(0)), true, false)).await;
    assert!(!root.exists());
}

/// `cua image build` hands back a disk under `build/`, and a VM made from it
/// is backed by it where it is: over budget, or with `--all`, that disk was
/// deleted from under the VM.
#[tokio::test]
async fn a_build_output_a_vm_is_backed_by_stays() {
    let d = tempfile::tempdir().unwrap();
    let l = Layout::new(d.path());
    let output = |name: &str| {
        let dir = l.build().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        cua_disk::qcow2::write_header(&dir.join("disk-arm64.qcow2"), None).unwrap();
        mark_used_at(&dir, days_ago(30));
        dir
    };
    let (used, unused) = (output("out-1"), output("out-2"));
    qemu_sandbox(&l, "dev", &used.join("disk-arm64.qcow2"));
    let s = Scanner::new(l.clone(), config(Budget::Off), None, None);

    // What the VM uses cannot be told: every output stays.
    let state = l.qemu().join("dev/state.json");
    let whole = std::fs::read(&state).unwrap();
    std::fs::write(&state, b"{").unwrap();
    for all in [false, true] {
        let g = collect(&s, opts(Some(Budget::Bytes(0)), all, false)).await;
        assert!(g.removed.is_empty(), "{:?}", g.removed);
    }
    std::fs::write(&state, whole).unwrap();

    let r = s.scan_at(now()).await;
    let item = r.items.iter().find(|i| i.name == "out-1").unwrap();
    assert_eq!(item.referenced_by, ["dev"]);
    for all in [false, true] {
        let g = collect(&s, opts(Some(Budget::Bytes(0)), all, false)).await;
        assert!(used.join("disk-arm64.qcow2").exists(), "{:?}", g.removed);
        assert_eq!(g.kept_referenced, 1);
    }
    assert!(!unused.exists());

    // The VM is gone: an output like any other.
    std::fs::remove_dir_all(l.qemu().join("dev")).unwrap();
    collect(&s, opts(Some(Budget::Bytes(0)), false, false)).await;
    assert!(!used.exists());
}

/// A checkpoint, freeze or fork (here: in another process) holds the lock
/// from before its layer exists until a state names it.
#[tokio::test]
async fn a_layer_in_the_making_is_neither_reported_nor_removed() {
    let d = tempfile::tempdir().unwrap();
    let l = Layout::new(d.path());
    let (golden, making, unused) = vm_disks(&l);
    let lock = std::fs::File::create(l.qemu().join("_golden.lock")).unwrap();
    lock.lock_shared().unwrap();
    let s = Scanner::new(l.clone(), config(Budget::Off), None, None);
    for dry_run in [true, false] {
        let g = collect(&s, opts(None, true, dry_run)).await;
        assert!(g.removed.iter().all(|r| r.item.kind != "qemu-layer"));
        assert!(g.notes.iter().any(|n| n.contains("being created")));
    }
    assert!(golden.exists(), "the disk may be layered on it");
    assert!(making.exists() && unused.exists());
    qemu_sandbox(&l, "dev", &making);
    lock.unlock().unwrap();
    collect(&s, opts(None, false, false)).await;
    assert!(making.exists() && !unused.exists());
}

/// QEMU warm-start memory snapshots (`_golden/<key>/`) are cache: counted
/// against the budget and evicted oldest first, but never one a sandbox's
/// disk is backed by, and never by a plain (budget-less) collection.
#[tokio::test]
async fn qemu_goldens_are_cache_evicted_by_lru_unless_in_use() {
    let d = tempfile::tempdir().unwrap();
    let l = Layout::new(d.path());
    let golden = |key: &str, used: SystemTime| {
        let dir = l.qemu().join("_golden").join(key);
        std::fs::create_dir_all(&dir).unwrap();
        let disk = dir.join("disk.qcow2");
        cua_disk::qcow2::write_header(&disk, None).unwrap();
        std::fs::write(dir.join("memory"), vec![1u8; 2 * MIB as usize]).unwrap();
        mark_used_at(&dir, used);
        dir
    };
    let in_use = golden("aaa", days_ago(30));
    let old = golden("bbb", days_ago(20));
    let fresh = golden("ccc", days_ago(1));
    qemu_sandbox(&l, "fork-of-aaa", &in_use.join("disk.qcow2"));

    let s = Scanner::new(l.clone(), config(Budget::Off), None, None);
    let report = s.scan_at(now()).await;
    let goldens: Vec<_> = report
        .items
        .iter()
        .filter(|i| i.kind == "qemu-golden")
        .collect();
    assert_eq!(goldens.len(), 3);
    assert!(
        goldens
            .iter()
            .all(|i| i.category == Category::Images && !i.orphan)
    );
    // A plain collection removes no golden.
    collect(&s, opts(None, false, false)).await;
    assert!(in_use.exists() && old.exists() && fresh.exists());
    // Over a tiny budget: the oldest unused one goes first; the one a fork
    // is backed by stays.
    collect(&s, opts(Some(Budget::Bytes(3 * MIB)), false, false)).await;
    assert!(in_use.exists(), "a golden a sandbox is backed by is kept");
    assert!(!old.exists(), "the least recently used golden is evicted");
}

// ------------------------------------------------------------ fake engine

#[derive(Default)]
struct FakeDocker {
    images: Mutex<Vec<DockerImage>>,
    containers: Vec<DockerContainer>,
    volumes: Mutex<Vec<DockerVolume>>,
    removed: Mutex<Vec<String>>,
}

fn labels(kv: &[(&str, &str)]) -> HashMap<String, String> {
    kv.iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[async_trait]
impl DockerApi for FakeDocker {
    async fn images(&self) -> Result<Vec<DockerImage>, String> {
        Ok(self.images.lock().unwrap().clone())
    }
    async fn containers(&self) -> Result<Vec<DockerContainer>, String> {
        Ok(self.containers.clone())
    }
    async fn managed_volumes(&self) -> Result<Vec<DockerVolume>, String> {
        Ok(self
            .volumes
            .lock()
            .unwrap()
            .iter()
            .filter(|v| cua_disk::docker::is_managed(&v.labels))
            .cloned()
            .collect())
    }
    async fn remove_image(&self, reference: &str) -> Result<(), String> {
        let mut imgs = self.images.lock().unwrap();
        let Some(pos) = imgs
            .iter()
            .position(|i| i.id == reference || i.tags.iter().any(|t| t == reference))
        else {
            return Err(format!("no such image {reference}"));
        };
        // Like the engine: refuse an image a container uses.
        if self.containers.iter().any(|c| c.image_id == imgs[pos].id) {
            return Err("image is being used by a container".into());
        }
        imgs.remove(pos);
        self.removed.lock().unwrap().push(reference.to_string());
        Ok(())
    }
    async fn remove_volume(&self, name: &str) -> Result<(), String> {
        self.volumes.lock().unwrap().retain(|v| v.name != name);
        self.removed.lock().unwrap().push(format!("volume:{name}"));
        Ok(())
    }
}

fn image(
    id: &str,
    tags: &[&str],
    l: HashMap<String, String>,
    size: u64,
    created: u64,
) -> DockerImage {
    DockerImage {
        id: id.into(),
        tags: tags.iter().map(|s| s.to_string()).collect(),
        labels: l,
        size,
        created,
    }
}

#[tokio::test]
async fn switching_to_builtin_preserves_and_prunes_desktop_images_on_their_own_engine() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path());
    let home = cua_vmm::container::home_tag_for(dir.path());
    let legacy = cua_vmm::container::ledger::PullLedger::new(layout.docker_pulls());
    let system = legacy.clone().desktop();
    let vm = legacy.clone().builtin();
    legacy.record("mine:latest", "private");
    let base = "linux:slim";
    system.record(base, "old");
    mark_used_at(&system.file(base), days_ago(40));
    vm.record(base, "new");
    let builtin = Arc::new(FakeDocker {
        images: Mutex::new(vec![image("new", &[base], labels(&[]), MIB, 1)]),
        containers: vec![DockerContainer {
            name: "running".into(),
            image_id: "new".into(),
            ..Default::default()
        }],
        ..Default::default()
    });
    let scanner = Scanner::new(layout, config(Budget::Off), Some(builtin.clone()), None)
        .with_builtin_runtime(None);
    collect(&scanner, opts(None, true, false)).await;
    assert_eq!(system.records()[0].image_id, "old");

    let prepared = "cua-vmm/prepared:warm-old";
    let desktop = Arc::new(FakeDocker {
        images: Mutex::new(vec![
            image("old", &[base], labels(&[]), MIB, 1),
            image(
                "saved",
                &[prepared],
                labels(&[("ai.cua.home", &home)]),
                MIB,
                2,
            ),
            image(
                "busy",
                &["cua-vmm/prepared:warm-busy"],
                labels(&[("ai.cua.home", &home)]),
                MIB,
                3,
            ),
            image("private", &["mine:latest"], labels(&[]), MIB, 4),
        ]),
        containers: vec![DockerContainer {
            name: "stopped".into(),
            image_id: "busy".into(),
            state: "exited".into(),
            ..Default::default()
        }],
        ..Default::default()
    });
    let scanner = scanner.with_builtin_runtime(Some(desktop.clone()));
    let report = scanner.scan_at(now()).await;
    assert_eq!(report.cache_bytes, 4 * MIB);
    collect(&scanner, opts(None, true, false)).await;
    let mut removed = desktop.removed.lock().unwrap().clone();
    removed.sort();
    assert_eq!(removed, [prepared, base]);
    assert!(builtin.removed.lock().unwrap().is_empty());
    assert!(system.records().is_empty());
    assert_eq!(vm.records()[0].image_id, "new");
    assert_eq!(legacy.records()[0].image_id, "private");
}

#[tokio::test]
async fn docker_gc_never_touches_unlabelled_or_referenced_objects() {
    let d = tempfile::tempdir().unwrap();
    let l = Layout::new(d.path());
    let old = 1_000_000; // unix seconds, long before `now()`
    let home = cua_vmm::container::home_tag_for(d.path());
    let managed = |kind: &str| {
        labels(&[
            ("ai.cua.managed", "true"),
            ("ai.cua.kind", kind),
            ("ai.cua.home", home.as_str()),
        ])
    };
    let other_home = labels(&[
        ("ai.cua.managed", "true"),
        ("ai.cua.kind", "build-image"),
        ("ai.cua.home", "0123456789ab"),
    ]);
    // The SDK pulled `alpine:3.20` (ledger) and `node:22` (the user later
    // re-pulled it: the engine's id no longer matches the record).
    let ledger = cua_vmm::container::ledger::PullLedger::new(l.docker_pulls());
    ledger.record("alpine:3.20", "sha256:pulled");
    mark_used_at(&ledger.file("alpine:3.20"), days_ago(40));
    ledger.record("node:22", "sha256:node-old");
    let fake = Arc::new(FakeDocker {
        images: Mutex::new(vec![
            // The user's own images: no label, no ledger record.
            image("sha256:user", &["python:3.12"], labels(&[]), GIB, old),
            image(
                "sha256:user2",
                &["myapp:dev"],
                labels(&[("maintainer", "me")]),
                GIB,
                old,
            ),
            image("sha256:node-new", &["node:22"], labels(&[]), GIB, old),
            // SDK build images: one used by a container, one not.
            image(
                "sha256:b1",
                &["cua-vmm/build:cua-b-1"],
                managed("build-image"),
                GIB,
                old,
            ),
            image(
                "sha256:b2",
                &["cua-vmm/build:cua-b-2"],
                managed("build-image"),
                GIB,
                old,
            ),
            // Another cua home's build image, and one from before the home
            // label (it belongs to the default home, not this temp one).
            image(
                "sha256:b3",
                &["cua-vmm/build:cua-b-3"],
                other_home,
                GIB,
                old,
            ),
            image(
                "sha256:b4",
                &["cua-vmm/build:cua-b-4"],
                labels(&[("ai.cua.managed", "true"), ("ai.cua.kind", "build-image")]),
                GIB,
                old,
            ),
            // A user checkpoint (SDK-labelled, but user data).
            image(
                "sha256:ck",
                &["cua-vmm/checkpoint:mine"],
                managed("checkpoint"),
                GIB,
                old,
            ),
            // Pulled by the SDK.
            image("sha256:pulled", &["alpine:3.20"], labels(&[]), GIB, old),
        ]),
        containers: vec![
            DockerContainer {
                id: "c1".into(),
                name: "named-box".into(),
                image_id: "sha256:b1".into(),
                labels: labels(&[
                    ("ai.cua.managed", "true"),
                    ("ai.cua.kind", "sandbox"),
                    ("ai.cua.home", home.as_str()),
                ]),
                state: "exited".into(),
                size_rw: 5 * MIB,
                ..Default::default()
            },
            // The user's container of their own image.
            DockerContainer {
                id: "c2".into(),
                name: "users-thing".into(),
                image_id: "sha256:user".into(),
                state: "exited".into(),
                ..Default::default()
            },
        ],
        volumes: Mutex::new(vec![
            DockerVolume {
                name: "users-volume".into(),
                labels: labels(&[]),
            },
            DockerVolume {
                name: "cua-scratch".into(),
                labels: labels(&[("ai.cua.managed", "true"), ("ai.cua.home", home.as_str())]),
            },
        ]),
        removed: Mutex::new(vec![]),
    });
    let s = Scanner::new(
        l.clone(),
        config(Budget::Bytes(0)),
        Some(fake.clone() as Arc<dyn DockerApi>),
        None,
    );
    let r = s.scan_at(now()).await;
    // Only SDK objects are listed.
    let listed: Vec<&str> = r.items.iter().map(|i| i.name.as_str()).collect();
    for user in ["python:3.12", "myapp:dev", "users-thing", "users-volume"] {
        assert!(
            !listed.contains(&user),
            "{user} must not be listed: {listed:?}"
        );
    }
    assert!(listed.contains(&"named-box"));
    let g = collect(&s, opts(None, true, false)).await;
    let removed = fake.removed.lock().unwrap().clone();
    assert_eq!(
        {
            let mut v = removed.clone();
            v.sort();
            v
        },
        vec![
            "alpine:3.20".to_string(),
            "cua-vmm/build:cua-b-2".to_string(),
            "volume:cua-scratch".to_string()
        ],
        "{g:?}"
    );
    let left: Vec<String> = fake
        .images
        .lock()
        .unwrap()
        .iter()
        .map(|i| i.id.clone())
        .collect();
    for keep in [
        "sha256:b3",
        "sha256:b4",
        "sha256:user",
        "sha256:user2",
        "sha256:node-new",
        "sha256:b1",
        "sha256:ck",
    ] {
        assert!(left.contains(&keep.to_string()), "{keep} was removed");
    }
    // The removed pull left the ledger; the stale node:22 record (its image
    // was replaced by the user) is dropped as an orphan record, never its
    // image.
    let recs: Vec<String> = ledger.records().into_iter().map(|r| r.reference).collect();
    assert!(recs.is_empty(), "{recs:?}");
}

/// A tag the SDK pulled and the user pulled again names the user's image now:
/// cleanup removes the image the SDK pulled, never the one that took its tag.
#[tokio::test]
async fn an_image_that_took_over_a_pulled_tag_is_never_removed() {
    let d = tempfile::tempdir().unwrap();
    let l = Layout::new(d.path());
    let ledger = cua_vmm::container::ledger::PullLedger::new(l.docker_pulls());
    for (reference, id) in [
        ("alpine:3.20", "sha256:alpine-old"),
        // The engine lists it by its short name.
        ("docker.io/library/redis:7", "sha256:redis-old"),
        ("node:22", "sha256:node-old"),
        ("debian:13", "sha256:debian"),
    ] {
        ledger.record(reference, id);
        mark_used_at(&ledger.file(reference), days_ago(40));
    }
    let of = |id: &str, tags: &[&str]| image(id, tags, labels(&[]), GIB, 1);
    let fake = Arc::new(FakeDocker {
        images: Mutex::new(vec![
            of("sha256:alpine-new", &["alpine:3.20"]),
            of("sha256:alpine-old", &[]),
            of("sha256:redis-new", &["redis:7"]),
            of("sha256:redis-old", &[]),
            of("sha256:node-new", &["node:22"]),
            // The user gave the old one a name of their own.
            of("sha256:node-old", &["mine:backup"]),
            // Not moved: still the SDK's.
            of("sha256:debian", &["debian:13"]),
        ]),
        ..Default::default()
    });
    let s = Scanner::new(
        l.clone(),
        config(Budget::Off),
        Some(fake.clone() as Arc<dyn DockerApi>),
        None,
    );
    let g = collect(&s, opts(None, true, false)).await;
    assert!(g.removed.iter().all(|r| r.error.is_none()), "{g:?}");
    let left: Vec<String> = (fake.images.lock().unwrap().iter())
        .map(|i| i.id.clone())
        .collect();
    assert_eq!(
        left,
        [
            "sha256:alpine-new",
            "sha256:redis-new",
            "sha256:node-new",
            "sha256:node-old"
        ]
    );
    // Nothing is left to say about them either.
    collect(&s, opts(None, true, false)).await;
    assert!(ledger.records().is_empty(), "{:?}", ledger.records());
    assert_eq!(fake.images.lock().unwrap().len(), 4);
}

// ------------------------------------------------------------ fake Lume

struct FakeLume {
    vms: Mutex<Vec<LumeVm>>,
}

#[async_trait]
impl LumeApi for FakeLume {
    async fn vms(&self) -> Result<Vec<LumeVm>, String> {
        Ok(self.vms.lock().unwrap().clone())
    }
    async fn delete(&self, name: &str) -> Result<(), String> {
        self.vms.lock().unwrap().retain(|v| v.name != name);
        Ok(())
    }
}

#[tokio::test]
async fn lume_bases_the_sdk_pulled_are_evicted_and_nothing_else() {
    use cua_vmm::lume::{OwnedKind, OwnedVms};
    let d = tempfile::tempdir().unwrap();
    let l = Layout::new(d.path());
    let owned = OwnedVms::new(l.lume_owned());
    owned.mark(
        "cua-base-old",
        OwnedKind::Base,
        Some("ghcr.io/trycua/macos:15"),
    );
    owned.mark(
        "cua-base-busy",
        OwnedKind::Base,
        Some("ghcr.io/trycua/macos:26"),
    );
    // my-mac was cloned from the base still pulling, not from cua-base-old.
    owned.mark("my-mac", OwnedKind::Instance, Some("cua-base-busy"));
    owned.mark("deleted-elsewhere", OwnedKind::Base, None);
    for n in [
        "cua-base-old",
        "cua-base-busy",
        "my-mac",
        "deleted-elsewhere",
    ] {
        mark_used_at(&owned.dir().join(format!("{n}.json")), days_ago(30));
    }
    // The newer pin of the same repository: cua-base-old is superseded.
    mark_used_at(&owned.dir().join("cua-base-busy.json"), days_ago(20));
    let vm = |n: &str, s: &str| LumeVm {
        name: n.into(),
        status: s.into(),
        allocated: 27 * GIB,
    };
    let fake = Arc::new(FakeLume {
        vms: Mutex::new(vec![
            vm("cua-base-old", "stopped"),
            vm("cua-base-busy", "pulling"),
            vm("my-mac", "stopped"),
            // The user's own VM (no ownership record).
            vm("users-vm", "stopped"),
        ]),
    });
    let s = Scanner::new(
        l.clone(),
        config(Budget::Bytes(GIB)),
        None,
        Some(fake.clone() as Arc<dyn LumeApi>),
    );
    let g = collect(&s, opts(None, false, false)).await;
    let left: Vec<String> = fake
        .vms
        .lock()
        .unwrap()
        .iter()
        .map(|v| v.name.clone())
        .collect();
    assert_eq!(left, vec!["cua-base-busy", "my-mac", "users-vm"], "{g:?}");
    assert!(!owned.owns("cua-base-old") && !owned.owns("deleted-elsewhere"));
    assert!(owned.owns("my-mac"));
}

#[tokio::test]
async fn a_warm_macos_state_stays_while_spaces_of_its_image_exist() {
    use cua_vmm::lume::{OwnedKind, OwnedVms, warm_vm_names};
    let d = tempfile::tempdir().unwrap();
    let l = Layout::new(d.path());
    let owned = OwnedVms::new(l.lume_owned());
    let [used, _] = warm_vm_names("cua-base-aaaaaaaaaaaa");
    let [unused, _] = warm_vm_names("cua-base-bbbbbbbbbbbb");
    owned.mark(&used, OwnedKind::Base, Some("ghcr.io/trycua/macos:26"));
    owned.mark(&unused, OwnedKind::Base, Some("ghcr.io/trycua/macos:15"));
    // A Space (cold, resumed from the state, or a warm-pool member) of the
    // first image.
    owned.mark("my-mac", OwnedKind::Instance, Some("cua-base-aaaaaaaaaaaa"));
    for n in [used.as_str(), unused.as_str(), "my-mac"] {
        mark_used_at(&owned.dir().join(format!("{n}.json")), days_ago(30));
    }
    let vm = |n: &str| LumeVm {
        name: n.into(),
        status: "stopped".into(),
        allocated: 27 * GIB,
    };
    let fake = Arc::new(FakeLume {
        vms: Mutex::new(vec![vm(&used), vm(&unused), vm("my-mac")]),
    });
    let s = Scanner::new(
        l.clone(),
        config(Budget::Bytes(GIB)),
        None,
        Some(fake.clone() as Arc<dyn LumeApi>),
    );
    let g = collect(&s, opts(None, false, false)).await;
    let left: Vec<String> = fake
        .vms
        .lock()
        .unwrap()
        .iter()
        .map(|v| v.name.clone())
        .collect();
    assert_eq!(left, vec![used.clone(), "my-mac".to_string()], "{g:?}");
}

#[tokio::test]
async fn report_totals_cover_every_category() {
    let d = tempfile::tempdir().unwrap();
    let l = Layout::new(d.path());
    cached_disk(&l, "aaa", 1, days_ago(1));
    std::fs::create_dir_all(l.logs()).unwrap();
    std::fs::write(l.daemon_log(), vec![b'x'; 8192]).unwrap();
    std::fs::create_dir_all(l.trajectories().join("m/1")).unwrap();
    std::fs::write(l.trajectories().join("m/1/shot.png"), vec![0u8; 8192]).unwrap();
    std::fs::write(d.path().join("credentials.json"), b"{}").unwrap();
    let s = Scanner::new(l, config(Budget::Auto), None, None);
    let r = s.scan_at(now()).await;
    let totals = r.totals();
    assert_eq!(totals.len(), Category::ALL.len());
    let get = |c: Category| totals.iter().find(|t| t.category == c).unwrap().bytes;
    assert!(get(Category::Images) >= MIB);
    assert!(get(Category::Logs) >= 8192);
    assert!(get(Category::Data) >= 8192);
    assert!(r.budget_bytes.is_some());
}

#[tokio::test]
async fn host_install_cache_is_counted_and_evicted_lru_but_downloads_in_flight_stay() {
    let d = tempfile::tempdir().unwrap();
    let l = Layout::new(d.path());
    let dir = l.installables();
    assert_eq!(dir, d.path().join("cache").join("installables"));
    std::fs::create_dir_all(&dir).unwrap();
    let file = |name: &str, mib: u64, used: SystemTime| -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, vec![3u8; (mib * MIB) as usize]).unwrap();
        mark_used_at(&p, used);
        p
    };
    let old = file(&format!("{}.tar.gz", "a".repeat(64)), 3, days_ago(9));
    let mid = file(&format!("{}.zip", "b".repeat(64)), 3, days_ago(5));
    let fresh = file(&format!("{}.tar.gz", "c".repeat(64)), 3, now());
    let pulling = file(&format!("{}.zip.part-0000abcd", "d".repeat(64)), 1, now());
    let abandoned = file(
        &format!("{}.zip.part-0000ef01", "e".repeat(64)),
        1,
        days_ago(3),
    );
    // Another cache next to it is data, not the install cache.
    std::fs::create_dir_all(d.path().join("cache").join("other")).unwrap();

    let s = Scanner::new(l.clone(), config(Budget::Bytes(4 * MIB)), None, None);
    let r = s.scan_at(now()).await;
    let ours: Vec<_> = r
        .items
        .iter()
        .filter(|i| i.category == Category::Installables)
        .collect();
    assert_eq!(ours.len(), 5, "{ours:?}");
    assert!(Category::Installables.is_cache());
    assert!(r.cache_bytes >= 11 * MIB);
    assert!(
        r.items
            .iter()
            .any(|i| i.category == Category::Data && i.name == "other")
    );
    let totals = r.totals();
    let inst = totals
        .iter()
        .find(|t| t.category == Category::Installables)
        .unwrap();
    assert_eq!(inst.items, 5);

    // Budget 4 MiB: the abandoned download is an orphan, then LRU evicts
    // the oldest archives; the fresh archive (grace) and the download in
    // flight stay.
    let g = collect(&s, opts(None, false, false)).await;
    assert!(
        !abandoned.exists() && !old.exists() && !mid.exists(),
        "{g:?}"
    );
    assert!(fresh.exists() && pulling.exists(), "{g:?}");

    // `--all` still keeps what is in flight or inside the grace period.
    let g = collect(&s, opts(Some(Budget::Off), true, false)).await;
    assert!(fresh.exists() && pulling.exists(), "{g:?}");
    assert!(d.path().join("cache").join("other").exists());
}

#[tokio::test]
async fn the_icon_cache_is_listed_and_pruned() {
    let d = tempfile::tempdir().unwrap();
    let l = Layout::new(d.path());
    let dir = l.icons();
    assert_eq!(dir, d.path().join("cache").join("icons"));
    std::fs::create_dir_all(&dir).unwrap();
    let icon = |name: &str, used: SystemTime| -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, vec![7u8; 4096]).unwrap();
        mark_used_at(&p, used);
        p
    };
    let old = icon("0123456789abcdef0123456789abcdef.png", days_ago(9));
    let old_1x = icon("0123456789abcdef0123456789abcdef@1x.png", days_ago(9));
    let svg = icon("fedcba9876543210fedcba9876543210.svg", days_ago(8));

    let s = Scanner::new(l.clone(), config(Budget::Bytes(GIB)), None, None);
    let r = s.scan_at(now()).await;
    let ours: Vec<_> = r
        .items
        .iter()
        .filter(|i| i.category == Category::Icons)
        .collect();
    assert_eq!(ours.len(), 3, "{ours:?}");
    assert!(Category::Icons.is_cache() && ours.iter().all(|i| i.evictable));
    // Not double counted as `cache/` data.
    assert!(
        !r.items
            .iter()
            .any(|i| i.category == Category::Data && i.name == "icons")
    );

    // `cua cache prune --all` evicts them.
    let g = collect(&s, opts(Some(Budget::Off), true, false)).await;
    assert!(!old.exists() && !old_1x.exists() && !svg.exists(), "{g:?}");
}

// ------------------------------------------------- base image policy
//
// QA 2026-10-04: a 28.6 GiB macOS base pulled for a create that failed was
// evicted 20 minutes later by daemon maintenance (the automatic budget, a
// tenth of free space, was smaller than the base), so the retry pulled it
// again. `BasePolicy::NeverAutoEvictInUse` keeps bases in use, the current
// pins and the base of a failed create; `--all` removes what no Space uses.

/// Lume ownership records with explicit pull and use times, and a fake Lume
/// listing every recorded VM (stopped, 28 GiB each).
struct Bases {
    _dir: tempfile::TempDir,
    owned: cua_vmm::lume::OwnedVms,
    lume: Arc<FakeLume>,
    scanner: Scanner,
}

impl Bases {
    /// `budget`: the cache budget; each base is 28 GiB.
    fn new(budget: u64) -> Self {
        let d = tempfile::tempdir().unwrap();
        let l = Layout::new(d.path());
        let owned = cua_vmm::lume::OwnedVms::new(l.lume_owned());
        let lume = Arc::new(FakeLume {
            vms: Mutex::new(vec![]),
        });
        let scanner = Scanner::new(
            l,
            config(Budget::Bytes(budget)),
            None,
            Some(lume.clone() as Arc<dyn LumeApi>),
        );
        Self {
            _dir: d,
            owned,
            lume,
            scanner,
        }
    }

    fn record(
        &self,
        name: &str,
        kind: cua_vmm::lume::OwnedKind,
        source: &str,
        pulled: SystemTime,
        used: SystemTime,
    ) {
        let rec = cua_vmm::lume::OwnedVm {
            name: name.into(),
            kind,
            source: Some(source.into()),
            created_at: pulled.duration_since(UNIX_EPOCH).unwrap().as_secs(),
            create_id: None,
            last_used: None,
        };
        std::fs::create_dir_all(self.owned.dir()).unwrap();
        let f = self.owned.dir().join(format!("{name}.json"));
        std::fs::write(&f, serde_json::to_vec(&rec).unwrap()).unwrap();
        mark_used_at(&f, used);
        self.lume.vms.lock().unwrap().push(LumeVm {
            name: name.into(),
            status: "stopped".into(),
            allocated: 28 * GIB,
        });
    }

    fn base(&self, name: &str, reference: &str, pulled: SystemTime, used: SystemTime) {
        self.record(
            name,
            cua_vmm::lume::OwnedKind::Base,
            reference,
            pulled,
            used,
        );
    }

    /// A Space cloned from `base`.
    fn space(&self, name: &str, base: &str) {
        self.record(
            name,
            cua_vmm::lume::OwnedKind::Instance,
            base,
            days_ago(1),
            days_ago(1),
        );
    }

    fn left(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .lume
            .vms
            .lock()
            .unwrap()
            .iter()
            .map(|v| v.name.clone())
            .collect();
        v.sort();
        v
    }
}

fn kept_why(g: &cua_disk::GcReport, name: &str) -> Option<cua_disk::KeepReason> {
    g.kept_bases
        .iter()
        .find(|k| k.name == name)
        .map(|k| k.why.clone())
}

#[tokio::test]
async fn a_budget_smaller_than_one_base_keeps_the_base_a_space_uses() {
    let b = Bases::new(26 * GIB);
    // Not the release's pin, idle for a month, but a Space was cloned from it.
    b.base(
        "cua-base-mac15",
        "ghcr.io/trycua/macos:15",
        days_ago(40),
        days_ago(30),
    );
    b.space("my-mac", "cua-base-mac15");
    let g = collect(&b.scanner, opts(None, false, false)).await;
    assert_eq!(b.left(), vec!["cua-base-mac15", "my-mac"], "{g:?}");
    assert!(g.removed.is_empty(), "{g:?}");
    assert_eq!(
        kept_why(&g, "cua-base-mac15"),
        Some(cua_disk::KeepReason::InUse {
            by: vec!["my-mac".into()]
        })
    );
    assert_eq!(g.kept_referenced, 1);
    // Not even an explicit `--all` removes a base a Space uses.
    let g = collect(&b.scanner, opts(Some(Budget::Off), true, false)).await;
    assert_eq!(b.left(), vec!["cua-base-mac15", "my-mac"], "{g:?}");
}

#[tokio::test]
async fn the_base_of_the_failed_create_at_22_05z_is_kept() {
    // QA 2026-10-04: ghcr.io/trycua/macos:26 pulled at 21:42Z, the create
    // failed at 21:45Z (its clone deleted), daemon maintenance at 22:05Z
    // with an automatic budget of ~26.5 GiB.
    let b = Bases::new(26 * GIB + GIB / 2);
    let pulled = now() - Duration::from_secs(23 * 60);
    b.base(
        "cua-base-3416f98dedcf",
        "ghcr.io/trycua/macos:26",
        pulled,
        now() - Duration::from_secs(20 * 60),
    );
    let g = collect(&b.scanner, opts(None, false, false)).await;
    assert_eq!(b.left(), vec!["cua-base-3416f98dedcf"], "{g:?}");
    assert_eq!(g.freed, 0);
    // The release's pin (unless CUA_IMAGE_MACOS replaces it); either way it
    // is kept for the retry.
    assert!(
        kept_why(&g, "cua-base-3416f98dedcf").is_some(),
        "{:?}",
        g.kept_bases
    );
}

#[tokio::test]
async fn a_failed_create_base_stays_until_a_newer_base_is_in_use() {
    let b = Bases::new(26 * GIB);
    // Not pinned, nothing cloned from it: a create from it failed.
    b.base(
        "cua-base-failed",
        "ghcr.io/trycua/macos:15@sha256:aa",
        days_ago(20),
        days_ago(20),
    );
    let g = collect(&b.scanner, opts(None, false, false)).await;
    assert_eq!(b.left(), vec!["cua-base-failed"], "{g:?}");
    assert_eq!(
        kept_why(&g, "cua-base-failed"),
        Some(cua_disk::KeepReason::NoNewerBaseInUse)
    );

    // A newer base whose create also failed: both stay for a retry.
    b.base(
        "cua-base-newer",
        "ghcr.io/trycua/macos:15@sha256:bb",
        days_ago(10),
        days_ago(10),
    );
    let g = collect(&b.scanner, opts(None, false, false)).await;
    assert_eq!(b.left(), vec!["cua-base-failed", "cua-base-newer"], "{g:?}");

    // A create from the newer base succeeds: the older one may go.
    b.space("my-mac", "cua-base-newer");
    let g = collect(&b.scanner, opts(None, false, false)).await;
    assert_eq!(b.left(), vec!["cua-base-newer", "my-mac"], "{g:?}");
    assert_eq!(g.removed.len(), 1, "{g:?}");
    assert_eq!(g.removed[0].item.name, "cua-base-failed");
    assert_eq!(g.removed[0].reason, "budget");
}

#[tokio::test]
async fn an_older_unreferenced_base_is_evicted() {
    let b = Bases::new(30 * GIB);
    // Superseded: an older digest of a tag, nothing cloned from it.
    b.base(
        "cua-base-old",
        "ghcr.io/trycua/macos:26-slim@sha256:00",
        days_ago(60),
        days_ago(30),
    );
    b.base(
        "cua-base-new",
        "ghcr.io/trycua/macos:26-slim@sha256:11",
        days_ago(5),
        days_ago(1),
    );
    b.space("my-mac", "cua-base-new");
    let g = collect(&b.scanner, opts(None, false, false)).await;
    assert_eq!(b.left(), vec!["cua-base-new", "my-mac"], "{g:?}");
    assert_eq!(g.removed.len(), 1, "{g:?}");
    assert_eq!(g.removed[0].item.name, "cua-base-old");
    assert!(!b.owned.owns("cua-base-old"));
    // The kept base is reported once, with why.
    assert_eq!(g.kept_bases.len(), 1, "{:?}", g.kept_bases);
    assert_eq!(g.kept_bases[0].name, "cua-base-new");
}

#[tokio::test]
async fn an_explicit_prune_all_removes_kept_bases_no_space_uses() {
    let b = Bases::new(26 * GIB);
    b.base(
        "cua-base-pin",
        "ghcr.io/trycua/macos:26",
        days_ago(3),
        days_ago(3),
    );
    b.base(
        "cua-base-failed",
        "ghcr.io/trycua/macos:15",
        days_ago(2),
        days_ago(2),
    );
    b.base(
        "cua-base-used",
        "ghcr.io/trycua/macos:26-slim",
        days_ago(4),
        days_ago(4),
    );
    b.space("my-mac", "cua-base-used");
    // Budget eviction keeps all three.
    let g = collect(&b.scanner, opts(None, false, false)).await;
    assert_eq!(b.left().len(), 4, "{g:?}");
    // `cua cache prune --all`: only the base a Space uses stays.
    let g = collect(&b.scanner, opts(Some(Budget::Off), true, false)).await;
    assert_eq!(b.left(), vec!["cua-base-used", "my-mac"], "{g:?}");
    assert!(g.removed.iter().all(|r| r.reason == "all"), "{g:?}");
    assert!(g.kept_bases.is_empty());
}
