use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::super::{EntryKind, FORK_OVERLAY, QemuConfig, QemuState, test_instance_state};
use super::*;
use crate::disk_image::testing::Qcow2;
use crate::process::ProcId;
use crate::runtime::Runtime as _;

const DISK: &[u8] = b"the golden disk's clusters";

fn rt(root: &Path, golden_keep: usize) -> QemuRuntime {
    QemuRuntime::new(QemuConfig {
        root: root.to_path_buf(),
        golden_keep,
        ..Default::default()
    })
}

/// A complete golden snapshot, last used `age` seconds ago.
fn golden(root: &Path, key: &str, age: u64) -> MemorySnapshot {
    let dir = root.join("_golden").join(key);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("meta.json"), b"{}").unwrap();
    let mut disk = Qcow2::default().bytes();
    disk.extend(DISK);
    std::fs::write(dir.join("disk.qcow2"), disk).unwrap();
    crate::disk::mark_used_at(
        &dir,
        std::time::SystemTime::now() - Duration::from_secs(age),
    );
    MemorySnapshot {
        ram_file: Some(dir.join("mem.ram")),
        dir,
        golden: true,
        one_shot: false,
        state_file: None,
        disk: None,
        free_page_reporting: false,
        headless: false,
        bulk: false,
    }
}

/// The golden disk is there, every byte of it.
fn intact(snap: &MemorySnapshot) -> bool {
    std::fs::read(snap.disk()).is_ok_and(|b| b.len() == (1 << 16) + DISK.len() && b.ends_with(DISK))
}

/// Writes an overlay on `backing`, named by its canonical path as
/// `img::create_overlay` does.
fn overlay(backing: &Path, disk: &Path) {
    std::fs::create_dir_all(disk.parent().unwrap()).unwrap();
    let backing = std::fs::canonicalize(backing).unwrap();
    Qcow2::overlay(backing.display(), "qcow2").write(disk);
}

/// Saves a stopped VM whose disk is an overlay on `backing`.
fn vm(r: &QemuRuntime, name: &str, backing: &Path) -> QemuState {
    let st = test_instance_state(name, &r.dir(name), false);
    overlay(backing, &st.disk);
    r.save(&st).unwrap();
    st
}

/// `drop_golden` refuses, says who uses `snap`, and leaves it whole.
#[track_caller]
fn refused(r: &QemuRuntime, snap: &MemorySnapshot, users: &[&str]) {
    let err = r.drop_golden(snap).expect_err("in use").to_string();
    for user in users {
        assert!(err.contains(user), "{user} is not in: {err}");
    }
    assert!(intact(snap));
}

#[test]
fn a_golden_disk_under_a_sandbox_is_not_dropped() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path(), 0);
    let snap = golden(d.path(), "k1", 10);
    let other = golden(d.path(), "k2", 10);
    vm(&r, "dev", &snap.disk());
    vm(&r, "ci", &snap.disk());
    refused(&r, &snap, &["k1", "sandbox 'dev'", "sandbox 'ci'"]);
    // Nor by the collections, whatever their budget.
    r.gc_golden(Path::new(""));
    assert!(intact(&snap));
    assert!(!other.dir.exists(), "unused, and beyond the budget");
    r.clear_golden().unwrap();
    assert!(intact(&snap));

    // Gone once its last overlay is.
    std::fs::remove_dir_all(r.dir("dev")).unwrap();
    refused(&r, &snap, &["sandbox 'ci'"]);
    std::fs::remove_dir_all(r.dir("ci")).unwrap();
    r.drop_golden(&snap).unwrap();
    let left: Vec<_> = std::fs::read_dir(r.golden_root()).unwrap().collect();
    assert!(left.is_empty(), "{left:?}");
    // Dropping it again is no error: two starts may both fail to restore it.
    r.drop_golden(&snap).unwrap();
}

/// What a start does when a golden snapshot does not restore: its own disk
/// leaves the golden one first, then the drop succeeds.
#[test]
fn a_vm_that_left_its_golden_disk_does_not_hold_it() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path(), 3);
    let snap = golden(d.path(), "k1", 10);
    let mut st = vm(&r, "dev", &snap.disk());
    st.restore_from = Some(snap.clone());
    r.save(&st).unwrap();
    refused(&r, &snap, &["sandbox 'dev'"]);

    let image = d.path().join("image.qcow2");
    Qcow2::default().write(&image);
    overlay(&image, &st.disk);
    refused(&r, &snap, &["sandbox 'dev'"]);
    st.restore_from = None;
    // The last launch mapped the golden RAM; the cold boot will not.
    st.ram_file = snap.ram_file.clone();
    r.save(&st).unwrap();
    r.drop_golden(&snap).unwrap();
    assert!(!snap.dir.exists());
}

#[test]
fn checkpoints_layers_and_unfinished_entries_hold_a_golden_disk() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path(), 0);
    let snap = golden(d.path(), "k1", 10);

    // A checkpoint: its layer is in the store, its entry only names it.
    let layer = r.layers_dir().join("vm-1.qcow2");
    overlay(&snap.disk(), &layer);
    let mut ck = test_instance_state("ck", &r.dir("ck"), false);
    ck.kind = EntryKind::Checkpoint;
    ck.disk = layer.clone();
    r.save(&ck).unwrap();
    refused(
        &r,
        &snap,
        &["checkpoint 'ck'", "disk layer _layers/vm-1.qcow2"],
    );

    // Through more layers than `backing_files` once followed.
    let mut top = layer;
    for i in 2..60 {
        let next = r.layers_dir().join(format!("vm-{i}.qcow2"));
        overlay(&top, &next);
        top = next;
    }
    vm(&r, "deep", &top);
    refused(&r, &snap, &["sandbox 'deep'"]);
    assert_eq!(
        super::super::backing_files(&r.dir("deep").join("disk")).len(),
        60
    );

    // A disk being made, with no state file yet; a checkpoint's helper.
    for (name, disk) in [("a", "disk.qcow2"), ("b", ".share/disk.qcow2")] {
        let other = golden(d.path(), name, 10);
        overlay(&other.disk(), &r.dir("new").join(disk));
        refused(&r, &other, &["unfinished sandbox 'new'"]);
    }
}

/// Disks name their backing file by canonical path. A root reached through
/// a symlink is spelled differently.
#[cfg(unix)]
#[test]
fn a_symlinked_root_hides_no_use() {
    let d = tempfile::tempdir().unwrap();
    let real = d.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let link = d.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let r = rt(&link, 0);
    let snap = golden(&link, "k1", 10);
    vm(&r, "dev", &snap.disk());
    refused(&r, &snap, &["sandbox 'dev'"]);
    r.gc_golden(Path::new(""));
    assert!(intact(&snap));
    // An entry's directory moved elsewhere and linked back.
    let away = d.path().join("away");
    std::fs::rename(r.dir("dev"), &away).unwrap();
    std::os::unix::fs::symlink(&away, r.dir("dev")).unwrap();
    refused(&r, &snap, &["sandbox 'dev'"]);
}

#[test]
fn what_cannot_be_read_counts_as_a_use() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path(), 0);
    let snap = golden(d.path(), "k1", 10);
    let state = r.dir("dev").join("state.json");
    std::fs::create_dir_all(r.dir("dev")).unwrap();
    std::fs::write(&state, b"{ \"disk\": ").unwrap();
    refused(&r, &snap, &["cannot tell", "state.json"]);
    r.gc_golden(Path::new(""));
    assert!(intact(&snap));
    assert!(r.clear_golden().is_err());
    assert!(intact(&snap));

    // A state file of another version, which this one cannot load.
    let from_later = serde_json::json!({"kind": "later", "restore_from": {"dir": snap.dir}});
    std::fs::write(&state, from_later.to_string()).unwrap();
    assert!(r.load("dev").is_err());
    refused(&r, &snap, &["sandbox 'dev'"]);

    // A disk whose header makes no sense.
    std::fs::write(&state, b"{}").unwrap();
    let mut broken = Qcow2::overlay("/x", "qcow2").bytes();
    broken[16..20].copy_from_slice(&u32::MAX.to_be_bytes());
    std::fs::write(r.dir("dev").join("disk.qcow2"), broken).unwrap();
    refused(&r, &snap, &["cannot tell", "disk.qcow2"]);

    std::fs::remove_dir_all(r.dir("dev")).unwrap();
    r.drop_golden(&snap).unwrap();
}

#[test]
fn only_a_golden_snapshot_of_this_root_is_dropped() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(&d.path().join("root"), 0);
    golden(r.cfg.root.as_path(), "k1", 10);
    let outside = golden(d.path(), "k1", 10);
    assert!(r.drop_golden(&outside).is_err());
    assert!(intact(&outside));
    let mut up = outside.clone();
    up.dir = r.golden_root().join("..").join("..").join("_golden/k1");
    assert!(r.drop_golden(&up).is_err());
    assert!(intact(&outside));
    let mut own = golden(r.cfg.root.as_path(), "k2", 10);
    own.golden = false;
    assert!(r.drop_golden(&own).is_err());
    assert!(intact(&own));
}

#[test]
fn collection_keeps_those_in_use_and_the_newest_unused() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path(), 1);
    let used_old = golden(d.path(), "aaa", 4000);
    let newest = golden(d.path(), "bbb", 10);
    let older = golden(d.path(), "ccc", 2000);
    let just_recorded = golden(d.path(), "ddd", 3000);
    let recording = d.path().join("_golden").join(".rec-1");
    std::fs::create_dir_all(&recording).unwrap();
    let left = d
        .path()
        .join("_golden")
        .join(format!("{TRASH_PREFIX}eee-1"));
    std::fs::create_dir_all(&left).unwrap();
    // An entry about to restore the oldest one, with no disk on it yet.
    let mut st = test_instance_state("vm", &r.dir("vm"), false);
    st.restore_from = Some(used_old.clone());
    r.save(&st).unwrap();
    r.gc_golden(&just_recorded.dir);
    assert!(intact(&used_old), "in use: kept, outside the budget");
    assert!(intact(&newest), "within the budget");
    assert!(!older.dir.exists(), "beyond the budget");
    assert!(intact(&just_recorded), "its VM is about to use it");
    assert!(recording.exists());
    assert!(!left.exists(), "an interrupted deletion is finished");
}

/// The exclusive and shared locks across runtimes, as across processes:
/// each opens the lock file for itself.
#[tokio::test]
async fn a_disk_in_the_making_and_a_removal_exclude_each_other() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = (rt(d.path(), 0), Arc::new(rt(d.path(), 0)));
    let snap = golden(d.path(), "k1", 10);

    // A create holds it: nothing names it yet, and it stays.
    let hold = a.hold_goldens().await.unwrap();
    let second = a.hold_goldens().await.unwrap();
    refused(&b, &snap, &["k1", "being created"]);
    b.gc_golden(Path::new(""));
    assert!(b.clear_golden().is_err());
    assert!(intact(&snap));
    // Its disk is written before it lets go.
    let st = vm(&a, "dev", &snap.disk());
    drop(hold);
    refused(&b, &snap, &["being created"]);
    drop(second);
    refused(&b, &snap, &["sandbox 'dev'"]);

    // A removal under way: the next create waits for its end.
    std::fs::remove_dir_all(a.dir(&st.name)).unwrap();
    let lock = a.lock_goldens().unwrap().expect("free");
    let waiting = tokio::spawn({
        let b = b.clone();
        async move { b.hold_goldens().await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!waiting.is_finished());
    drop(lock);
    waiting.await.unwrap().unwrap();
    a.drop_golden(&snap).unwrap();
}

/// Starts take the lock along with the snapshot.
#[tokio::test]
async fn a_golden_snapshot_is_handed_out_with_the_lock() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path(), 0);
    let snap = golden(d.path(), "k1", 10);
    let image = d.path().join("image.qcow2");
    Qcow2::default().write(&image);
    let image = crate::disk_image::AdmittedDisk::admit(&image).unwrap();
    let st = test_instance_state("vm", &r.dir("vm"), false);
    let spec = crate::types::StartSpec::new("vm", crate::types::ImageSource::Existing);
    let (got, hold) = r.golden(&st, &spec, &image, "k1").await.unwrap();
    assert_eq!(got.dir, snap.dir);
    refused(&r, &snap, &["being created"]);
    drop(hold);
    r.drop_golden(&snap).unwrap();
}

/// Creates race removals: no VM ever ends up on a disk that is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn racing_creates_and_drops_never_orphan_a_disk() {
    let d = tempfile::tempdir().unwrap();
    let snap = golden(d.path(), "k1", 10);
    let done = Arc::new(AtomicBool::new(false));
    let dropper = std::thread::spawn({
        let (r, done) = (rt(d.path(), 0), done.clone());
        move || {
            let mut dropped = 0;
            while !done.load(Ordering::SeqCst) {
                if r.drop_golden(&snap).is_ok() {
                    dropped += 1;
                    // Recorded again, whole at once.
                    let staged = tempfile::tempdir().unwrap();
                    let new = golden(staged.path(), "k1", 10);
                    let tmp = r.golden_root().join(".rec-1");
                    std::fs::create_dir_all(&tmp).unwrap();
                    for f in ["meta.json", "disk.qcow2"] {
                        std::fs::copy(new.dir.join(f), tmp.join(f)).unwrap();
                    }
                    std::fs::rename(&tmp, &snap.dir).unwrap();
                }
            }
            dropped
        }
    });
    let creators: Vec<_> = (0..4)
        .map(|n| {
            let root = d.path().to_path_buf();
            tokio::spawn(async move {
                let r = rt(&root, 0);
                let disk = root.join("_golden/k1/disk.qcow2");
                let mut made = 0;
                for i in 0..60 {
                    let name = format!("vm-{n}-{i}");
                    let hold = r.hold_goldens().await.unwrap();
                    if !disk.exists() {
                        drop(hold);
                        tokio::time::sleep(Duration::from_millis(2)).await;
                        continue;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    vm(&r, &name, &disk);
                    drop(hold);
                    made += 1;
                    tokio::time::sleep(Duration::from_millis(2)).await;
                    assert!(disk.exists(), "{name} lost its backing file");
                    std::fs::remove_dir_all(r.dir(&name)).unwrap();
                }
                made
            })
        })
        .collect();
    let mut made = 0;
    for c in creators {
        made += c.await.unwrap();
    }
    // Some removal gets its turn once the creates are over.
    tokio::time::sleep(Duration::from_millis(200)).await;
    done.store(true, Ordering::SeqCst);
    assert!(dropper.join().unwrap() > 0);
    assert!(made > 0);
}

/// A fork of a checkpoint and the claim of a pool member wait for a removal
/// under way, and what they make holds the snapshot after.
#[tokio::test]
async fn forks_and_claims_take_the_lock() {
    let d = tempfile::tempdir().unwrap();
    let r = Arc::new(rt(d.path(), 0));
    let snap = golden(d.path(), "k1", 10);
    let layer = r.layers_dir().join("vm-1.qcow2");
    overlay(&snap.disk(), &layer);
    let mut ck = test_instance_state("ck", &r.dir("ck"), false);
    ck.kind = EntryKind::Checkpoint;
    ck.disk = layer.clone();
    r.save(&ck).unwrap();
    // Made at the first fork, with `qemu-img`; copied for each.
    overlay(&layer, &r.dir("ck").join(FORK_OVERLAY));
    // A running member (its process is this one).
    let mut member = vm(&r, "member", &snap.disk());
    member.set_process(ProcId::of(std::process::id()));
    r.save(&member).unwrap();

    let lock = r.lock_goldens().unwrap().expect("free");
    let fork = tokio::spawn({
        let r = r.clone();
        async move { r.fork("ck", "f1").await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!fork.is_finished() && !r.dir("f1").exists());
    drop(lock);
    fork.await.unwrap().unwrap();
    refused(&r, &snap, &["sandbox 'f1'", "checkpoint 'ck'"]);

    let lock = r.lock_goldens().unwrap().expect("the fork let go");
    let claim = tokio::spawn({
        let r = r.clone();
        async move { r.claim("member", "space", &Default::default()).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!claim.is_finished() && r.dir("member").exists());
    drop(lock);
    claim.await.unwrap().unwrap();
    refused(&r, &snap, &["sandbox 'space'"]);
}
