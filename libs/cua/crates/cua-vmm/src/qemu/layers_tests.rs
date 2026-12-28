use std::sync::Arc;
use std::time::Duration;

use super::super::{FORK_OVERLAY, QemuConfig, test_instance_state};
use super::*;
use crate::disk_image::testing::Qcow2;
use crate::runtime::Runtime as _;

fn rt(root: &Path) -> QemuRuntime {
    QemuRuntime::new(QemuConfig {
        root: root.to_path_buf(),
        ..Default::default()
    })
}

fn gc(r: &QemuRuntime) -> Result<()> {
    r.gc_layers(&r.lock_goldens().unwrap().expect("free"))
}

fn overlay(backing: &Path, disk: &Path) {
    std::fs::create_dir_all(disk.parent().unwrap()).unwrap();
    let backing = std::fs::canonicalize(backing).unwrap();
    Qcow2::overlay(backing.display(), "qcow2").write(disk);
}

/// Layer `name`, on `backing` or on nothing.
fn layer(r: &QemuRuntime, name: &str, backing: Option<&Path>) -> PathBuf {
    let path = r.layers_dir().join(name);
    std::fs::create_dir_all(r.layers_dir()).unwrap();
    match backing {
        Some(b) => overlay(b, &path),
        None => Qcow2::default().write(&path),
    }
    path
}

/// Saves a stopped VM whose disk is an overlay on `backing`.
fn vm(r: &QemuRuntime, name: &str, backing: &Path) -> QemuState {
    let st = test_instance_state(name, &r.dir(name), false);
    overlay(backing, &st.disk);
    r.save(&st).unwrap();
    st
}

/// Saves a checkpoint, the only one to name `disk`.
fn checkpoint(r: &QemuRuntime, name: &str, disk: &Path) -> QemuState {
    let mut ck = test_instance_state(name, &r.dir(name), false);
    ck.kind = EntryKind::Checkpoint;
    ck.disk = disk.to_path_buf();
    r.save(&ck).unwrap();
    ck
}

/// The collection fails, says `why`, and every layer is still there.
#[track_caller]
fn refused(r: &QemuRuntime, why: &str) {
    let list = || {
        let mut names: Vec<_> = std::fs::read_dir(r.layers_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let before = list();
    let err = gc(r).expect_err("not all can be read").to_string();
    assert!(err.contains("cannot tell") && err.contains(why), "{err}");
    assert_eq!(list(), before);
}

#[test]
fn only_layers_nothing_leads_to_are_collected() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path());
    let bottom = layer(&r, "bottom", None);
    let middle = layer(&r, "middle", Some(&bottom));
    let shared = layer(&r, "shared", None);
    let forked = layer(&r, "forked", None);
    let making = layer(&r, "making", None);
    let unused_low = layer(&r, "unused-low", None);
    let unused = layer(&r, "unused", Some(&unused_low));
    vm(&r, "dev", &middle);
    checkpoint(&r, "ck", &shared);
    overlay(&forked, &r.dir("ck").join(FORK_OVERLAY));
    // A disk with no state file yet.
    overlay(&making, &r.dir("new").join("disk.qcow2"));
    gc(&r).unwrap();
    for kept in [&bottom, &middle, &shared, &forked, &making] {
        assert!(kept.exists(), "{}", kept.display());
    }
    assert!(!unused.exists() && !unused_low.exists());
}

#[test]
fn an_unreadable_state_keeps_every_layer() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path());
    let named = layer(&r, "named", None);
    let unused = layer(&r, "unused", None);
    let ck = checkpoint(&r, "ck", &named);
    let state = r.state_path("ck");
    let whole = std::fs::read(&state).unwrap();
    // Cut short, emptied by a power loss, of another version, not a file.
    for bad in [
        &whole[..whole.len() / 2],
        b"",
        b"{}",
        b"{\"kind\":\"later\"}",
    ] {
        std::fs::write(&state, bad).unwrap();
        refused(&r, "state.json");
    }
    std::fs::remove_file(&state).unwrap();
    std::fs::create_dir(&state).unwrap();
    refused(&r, "state.json");
    std::fs::remove_dir(&state).unwrap();
    r.save(&ck).unwrap();
    gc(&r).unwrap();
    assert!(named.exists() && !unused.exists());
}

#[test]
fn a_broken_disk_chain_keeps_every_layer() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path());
    let bottom = layer(&r, "bottom", None);
    let middle = layer(&r, "middle", Some(&bottom));
    let st = vm(&r, "dev", &middle);
    let whole = std::fs::read(&middle).unwrap();

    // A header that makes no sense, one cut short, none, and no file.
    let mut broken = whole.clone();
    broken[16..20].copy_from_slice(&u32::MAX.to_be_bytes());
    let mut zeroed_40 = whole[..40].to_vec();
    zeroed_40[8..20].fill(0);
    let mut zeroed_71 = whole[..71].to_vec();
    zeroed_71[8..20].fill(0);
    let mut off_only = whole.clone();
    off_only[16..20].fill(0);
    let mut len_only = whole.clone();
    len_only[8..16].fill(0);
    for bad in [
        &whole[..4],
        &whole[..12],
        &whole[..24],
        &zeroed_40[..],
        &zeroed_71[..],
    ] {
        std::fs::write(&middle, bad).unwrap();
        assert_eq!(
            next_backing(&middle).unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        refused(&r, "middle");
    }
    for bad in [&broken[..], &off_only[..], &len_only[..]] {
        std::fs::write(&middle, bad).unwrap();
        assert_eq!(
            next_backing(&middle).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        refused(&r, "middle");
    }
    for plain in [&b""[..], &b"QFI"[..], &b"12345\n"[..]] {
        let probe = d.path().join("plain.pid");
        std::fs::write(&probe, plain).unwrap();
        assert_eq!(next_backing(&probe).unwrap(), None);
    }
    std::fs::write(&middle, b"").unwrap();
    refused(&r, "middle");
    std::fs::remove_file(&middle).unwrap();
    refused(&r, "middle");
    std::fs::write(&middle, &whole).unwrap();

    // The disk itself: truncated, emptied, or moved to the layers by a
    // checkpoint that was cut short.
    let disk = std::fs::read(&st.disk).unwrap();
    std::fs::write(&st.disk, &disk[..4]).unwrap();
    refused(&r, "disk");
    std::fs::write(&st.disk, b"").unwrap();
    refused(&r, "'dev'");
    std::fs::rename(&st.disk, r.layers_dir().join("dev-1")).unwrap();
    refused(&r, "'dev'");
    std::fs::remove_file(r.layers_dir().join("dev-1")).unwrap();
    std::fs::write(&st.disk, disk).unwrap();
    gc(&r).unwrap();
    assert!(bottom.exists() && middle.exists());
}

#[cfg(unix)]
#[test]
fn an_entry_on_a_missing_volume_keeps_every_layer() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(&d.path().join("root"));
    let low = layer(&r, "low", None);
    vm(&r, "dev", &low);
    let away = d.path().join("away");
    std::fs::rename(r.dir("dev"), &away).unwrap();
    std::os::unix::fs::symlink(&away, r.dir("dev")).unwrap();
    gc(&r).unwrap();
    assert!(low.exists());
    let unplugged = d.path().join("unplugged");
    std::fs::rename(&away, &unplugged).unwrap();
    refused(&r, "dev");
}

/// A link among the layers never leads the collection to another file.
#[cfg(unix)]
#[test]
fn a_link_in_the_layers_is_not_followed() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(&d.path().join("root"));
    layer(&r, "unused", None);
    let outside = d.path().join("outside");
    std::fs::write(&outside, b"x").unwrap();
    std::os::unix::fs::symlink(&outside, r.layers_dir().join("link")).unwrap();
    gc(&r).unwrap();
    assert!(outside.exists() && !r.layers_dir().join("unused").exists());
}

/// Deleting a VM works when another entry is unreadable, and keeps the
/// layers.
#[tokio::test]
async fn a_delete_succeeds_and_keeps_layers_it_cannot_judge() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path());
    let low = layer(&r, "low", None);
    let named = layer(&r, "named", None);
    vm(&r, "dev", &low);
    let ck = checkpoint(&r, "ck", &named);
    std::fs::write(r.state_path("ck"), b"{").unwrap();
    r.delete("dev").await.unwrap();
    assert!(!r.dir("dev").exists());
    assert!(low.exists() && named.exists());
    // The next collection that can read everything takes what is unused.
    r.save(&ck).unwrap();
    r.collect_layers().await;
    assert!(!low.exists() && named.exists());
}

/// Two runtimes on one root, as two processes: each opens the lock file for
/// itself.
#[tokio::test]
async fn a_collection_waits_for_a_disk_in_the_making() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = (rt(d.path()), Arc::new(rt(d.path())));
    // A freeze: the layer is there, and nothing names it yet.
    let hold = a.hold_goldens().await.unwrap();
    let frozen = layer(&a, "frozen", None);
    let unused = layer(&a, "unused", None);
    let collect = tokio::spawn({
        let b = b.clone();
        async move { b.collect_layers().await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!collect.is_finished() && frozen.exists() && unused.exists());
    // It does not keep this process's other work waiting.
    drop(
        tokio::time::timeout(Duration::from_secs(2), b.lock.lock())
            .await
            .expect("the runtime lock is free"),
    );
    vm(&a, "dev", &frozen);
    drop(hold);
    collect.await.unwrap();
    assert!(frozen.exists() && !unused.exists());
}

/// One that takes too long is not waited for, and loses nothing.
#[tokio::test]
async fn a_collection_gives_up_on_a_long_write() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = (rt(d.path()), rt(d.path()));
    let _hold = a.hold_goldens().await.unwrap();
    let frozen = layer(&a, "frozen", None);
    b.collect_layers().await;
    assert!(frozen.exists());
}

/// A fork in another process waits for a collection under way.
#[tokio::test]
async fn a_fork_waits_for_a_collection() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = (rt(d.path()), Arc::new(rt(d.path())));
    let low = layer(&a, "low", None);
    checkpoint(&a, "ck", &low);
    // Made at the first fork, with `qemu-img`; copied for each.
    overlay(&low, &a.dir("ck").join(FORK_OVERLAY));
    let lock = a.lock_goldens().unwrap().expect("free");
    let fork = tokio::spawn({
        let b = b.clone();
        async move { b.fork("ck", "f1").await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!fork.is_finished() && !b.dir("f1").exists());
    a.gc_layers(&lock).unwrap();
    drop(lock);
    fork.await.unwrap().unwrap();
    // The fork alone holds the layer now.
    a.delete("ck").await.unwrap();
    assert!(low.exists());
    a.delete("f1").await.unwrap();
    assert!(!low.exists());
}

/// An imported checkpoint stays while a state or a disk leads to it.
#[test]
fn imported_files_in_use_are_kept() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(d.path());
    let import = |digest: &str| {
        let dir = r.imported_dir(digest);
        std::fs::create_dir_all(&dir).unwrap();
        let disk = dir.join("disk.qcow2");
        Qcow2::default().write(&disk);
        let old = std::time::SystemTime::now() - Duration::from_secs(3600);
        filetime::set_file_mtime(&dir, old.into()).unwrap();
        disk
    };
    let (named, below, unused) = (import("one"), import("two"), import("three"));
    checkpoint(&r, "ck", &named);
    vm(&r, "dev", &below);
    let whole = std::fs::read(r.state_path("ck")).unwrap();
    std::fs::write(r.state_path("ck"), b"{").unwrap();
    assert!(gc(&r).is_err());
    assert!(named.exists() && below.exists() && unused.exists());
    std::fs::write(r.state_path("ck"), whole).unwrap();
    gc(&r).unwrap();
    assert!(named.exists() && below.exists() && !unused.exists());
}

/// A live fork whose snapshot disk is missing or empty keeps every layer below.
#[test]
fn a_missing_or_empty_live_fork_snapshot_disk_keeps_every_layer() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(&d.path().join("root"));
    let low = layer(&r, "low", None);
    let unused = layer(&r, "unused", None);
    let snap = r.dir("fork").join("snapshot").join("disk.qcow2");
    overlay(&low, &snap);
    let snap_bytes = std::fs::read(&snap).unwrap();
    let mut st = test_instance_state("fork", &r.dir("fork"), false);
    st.disk = r.dir("fork").join("disk.qcow2");
    overlay(&snap, &st.disk);
    r.save(&st).unwrap();

    std::fs::remove_file(&snap).unwrap();
    refused(&r, "snapshot");
    assert!(low.exists());

    std::fs::write(&snap, b"").unwrap();
    refused(&r, "snapshot");
    assert!(low.exists());

    std::fs::write(&snap, b"not-qcow2").unwrap();
    refused(&r, "snapshot");
    assert!(low.exists());

    std::fs::write(&snap, snap_bytes).unwrap();
    gc(&r).unwrap();
    assert!(low.exists() && !unused.exists());
}

/// Root containment protects `_golden/` and `_imported/` while allowing a
/// non-empty raw base in `_imported/` and external base images outside root.
#[test]
fn root_containment_handles_golden_imported_raw_and_external_bases() {
    let d = tempfile::tempdir().unwrap();
    let r = rt(&d.path().join("root"));
    let low = layer(&r, "low", None);
    let golden = r.cfg.root.join("_golden/k1/disk.qcow2");
    overlay(&low, &golden);
    let golden_bytes = std::fs::read(&golden).unwrap();
    vm(&r, "gvm", &golden);
    std::fs::remove_file(&golden).unwrap();
    refused(&r, "k1");
    std::fs::write(&golden, b"").unwrap();
    refused(&r, "k1");
    std::fs::write(&golden, golden_bytes).unwrap();

    let imp_dir = r.imported_dir("rawbase");
    std::fs::create_dir_all(&imp_dir).unwrap();
    let imp_raw = imp_dir.join("base.raw");
    std::fs::write(&imp_raw, b"raw-disk-bytes").unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(3600);
    filetime::set_file_mtime(&imp_dir, old.into()).unwrap();
    vm(&r, "ivm", &imp_raw);

    let outside = d.path().join("outside.raw");
    std::fs::write(&outside, b"external").unwrap();
    vm(&r, "evm", &outside);

    let unused = layer(&r, "unused", None);
    gc(&r).unwrap();
    assert!(low.exists() && imp_raw.exists() && !unused.exists());

    // Empty raw file inside `_imported/` fails closed.
    let imp_bytes = std::fs::read(&imp_raw).unwrap();
    std::fs::write(&imp_raw, b"").unwrap();
    refused(&r, "base.raw");
    std::fs::write(&imp_raw, imp_bytes).unwrap();

    // Missing external base image outside root remains exempt.
    std::fs::remove_file(&outside).unwrap();
    let unused2 = layer(&r, "unused2", None);
    gc(&r).unwrap();
    assert!(low.exists() && imp_raw.exists() && !unused2.exists());
}

/// An imported directory named by its canonical path stays even when the root
/// is reached through a symlink.
#[cfg(unix)]
#[test]
fn gc_imported_matches_canonical_path_in_state_json() {
    let d = tempfile::tempdir().unwrap();
    let real_root = d.path().join("real");
    let link_root = d.path().join("link");
    std::fs::create_dir_all(&real_root).unwrap();
    std::os::unix::fs::symlink(&real_root, &link_root).unwrap();
    let r = rt(&link_root);
    let imp_dir = r.imported_dir("canon");
    std::fs::create_dir_all(&imp_dir).unwrap();
    let iso = imp_dir.join("seed.iso");
    std::fs::write(&iso, b"iso").unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(3600);
    filetime::set_file_mtime(&imp_dir, old.into()).unwrap();

    let real_iso = std::fs::canonicalize(&iso).unwrap();
    let low = layer(&r, "low", None);
    let mut st = vm(&r, "dev", &low);
    st.seed_iso = Some(real_iso);
    r.save(&st).unwrap();

    gc(&r).unwrap();
    assert!(iso.exists());
}
