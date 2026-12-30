// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Stores a browser never wrote: damaged or crafted database files, names and
//! symlinks that lead out of the folder, and items that would land on another
//! site. Each is an error that leaves the files alone.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use cua_chromium_storage::dpapi::{self, FakeDpapi};
use cua_chromium_storage::{LocalStorageItem, count_by_origin, delete, read, write};
use rusty_leveldb::{DB, Options};

fn item(key: &str, value: &str) -> LocalStorageItem {
    LocalStorageItem {
        origin: "https://a.example".into(),
        key: key.into(),
        value: value.into(),
        key_raw: None,
        value_raw: None,
    }
}

/// A store with one item, in a folder of its own.
fn store() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("leveldb");
    write(&dir, &[item("k", "v")], 1).unwrap();
    (root, dir)
}

/// A store whose one value is in a table.
fn table_store() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("leveldb");
    let mut db = DB::open(&dir, Options::default()).unwrap();
    db.put(b"_https://a.example\x00\x01k", b"\x01v").unwrap();
    db.compact_range(b"\x00", b"\xff").unwrap();
    db.close().unwrap();
    (root, dir)
}

/// The newest file of the store with `part` in its name.
fn newest(dir: &Path, part: &str) -> PathBuf {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.file_name().unwrap().to_str().unwrap().contains(part))
        .collect();
    found.sort();
    found.pop().unwrap()
}

/// CRC-32C (Castagnoli), masked as LevelDB stores it.
fn masked_crc(parts: &[&[u8]]) -> u32 {
    let mut crc = !0u32;
    for b in parts.iter().copied().flatten() {
        crc ^= u32::from(*b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0x82f6_3b78 & (crc & 1).wrapping_neg());
        }
    }
    (!crc).rotate_right(15).wrapping_add(0xa282_ead8)
}

/// Appends `data` to a log as one whole record with a valid checksum.
fn append_record(log: &Path, data: &[u8]) {
    let mut f = std::fs::OpenOptions::new().append(true).open(log).unwrap();
    f.write_all(&masked_crc(&[&[1], data]).to_le_bytes())
        .unwrap();
    f.write_all(&(data.len() as u16).to_le_bytes()).unwrap();
    f.write_all(&[1]).unwrap();
    f.write_all(data).unwrap();
}

/// Every operation refuses the store, and none changes a file it read.
fn refused(dir: &Path) {
    let files = || {
        let mut v: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| !p.file_name().unwrap().to_str().unwrap().starts_with("LO"))
            .map(|p| (p.clone(), std::fs::read(&p).unwrap()))
            .collect();
        v.sort();
        v
    };
    let before = files();
    let key = b"_https://a.example\x00\x01k".to_vec();
    assert!(read(dir).is_err());
    assert!(count_by_origin(dir).is_err());
    assert!(write(dir, &[item("new", "x")], 1).is_err());
    assert!(delete(dir, &[key]).is_err());
    assert!(before == files(), "a refused store was changed");
}

#[test]
fn a_current_that_leads_out_of_the_store_is_refused() {
    let (root, dir) = store();
    let (_other_root, other) = store();
    let outside = root.path().join("other");
    std::fs::rename(&other, &outside).unwrap();
    let name = std::fs::read_to_string(outside.join("CURRENT")).unwrap();
    std::fs::write(dir.join("CURRENT"), format!("../other/{name}")).unwrap();
    let manifest = outside.join(name.trim());
    let before = std::fs::read(&manifest).unwrap();
    refused(&dir);
    assert_eq!(std::fs::read(&manifest).unwrap(), before);
}

#[test]
fn a_cut_table_is_refused() {
    let (_root, dir) = table_store();
    assert_eq!(read(&dir).unwrap().len(), 1);
    std::fs::write(newest(&dir, ".ldb"), b"short").unwrap();
    refused(&dir);
}

#[test]
fn a_table_that_is_not_one_is_refused() {
    let (_root, dir) = table_store();
    let table = newest(&dir, ".ldb");
    let len = std::fs::metadata(&table).unwrap().len() as usize;
    std::fs::write(&table, vec![0xffu8; len]).unwrap();
    refused(&dir);
}

#[test]
fn a_table_with_a_damaged_block_is_refused_not_read_as_empty() {
    let (_root, dir) = table_store();
    let table = newest(&dir, ".ldb");
    let mut bytes = std::fs::read(&table).unwrap();
    bytes[4] ^= 0x40;
    std::fs::write(&table, bytes).unwrap();
    refused(&dir);
}

#[test]
fn a_logged_write_with_an_impossible_length_is_refused() {
    let (_root, dir) = store();
    // One put whose key is said to be 2^62 bytes.
    let mut batch = 100u64.to_le_bytes().to_vec();
    batch.extend(1u32.to_le_bytes());
    batch.push(1);
    batch.extend([0x80; 8]);
    batch.push(0x40);
    append_record(&newest(&dir, ".log"), &batch);
    refused(&dir);
}

#[test]
fn a_manifest_with_an_impossible_level_is_refused() {
    let (_root, dir) = store();
    // Tag 7, a new table: level 99, number 5, 10 bytes, "a" to "b".
    let key = |c: u8| [&[9, c][..], &[1, 0, 0, 0, 0, 0, 0, 0]].concat();
    let edit = [&[7, 99, 5, 10][..], &key(b'a'), &key(b'b')].concat();
    append_record(&newest(&dir, "MANIFEST"), &edit);
    refused(&dir);
}

#[test]
fn a_manifest_with_an_impossible_length_is_refused() {
    let (_root, dir) = store();
    // Tag 1, the comparator's name: 2^62 bytes.
    let mut edit = vec![1];
    edit.extend([0x80; 8]);
    edit.push(0x40);
    append_record(&newest(&dir, "MANIFEST"), &edit);
    refused(&dir);
}

#[test]
fn a_log_whose_last_write_was_cut_reads_and_takes_new_writes() {
    let (_root, dir) = store();
    let log = newest(&dir, ".log");
    let whole = std::fs::read(&log).unwrap();
    append_record(&log, &[0; 40]);
    let torn = std::fs::read(&log).unwrap();
    std::fs::write(&log, &torn[..whole.len() + 20]).unwrap();
    assert_eq!(read(&dir).unwrap(), [item("k", "v")]);
    write(&dir, &[item("k", "w")], 1).unwrap();
    assert_eq!(read(&dir).unwrap(), [item("k", "w")]);
}

/// The files of the store that hold `needle`.
fn holding(dir: &Path, needle: &str) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            let bytes = std::fs::read(p).unwrap();
            bytes.windows(needle.len()).any(|w| w == needle.as_bytes())
        })
        .collect()
}

#[test]
fn a_deleted_value_is_in_no_file_of_the_store() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("leveldb");
    write(&dir, &[item("a", "kept-a"), item("z", "kept-z")], 1).unwrap();
    let ours = [item("m", "fixture-session"), item("n", "fixture-session")];
    let w = write(&dir, &ours, 1).unwrap();
    assert!(!holding(&dir, "fixture-session").is_empty());
    assert_eq!(delete(&dir, &w.keys).unwrap(), 2);
    assert_eq!(holding(&dir, "fixture-session"), [] as [PathBuf; 0]);
    assert_eq!(
        read(&dir).unwrap(),
        [item("a", "kept-a"), item("z", "kept-z")]
    );
}

#[test]
fn a_replaced_value_is_in_no_file_of_the_store() {
    let (_root, dir) = store();
    write(&dir, &[item("k", "fixture-session")], 1).unwrap();
    write(&dir, &[item("k", "mine")], 1).unwrap();
    assert_eq!(holding(&dir, "fixture-session"), [] as [PathBuf; 0]);
    assert_eq!(read(&dir).unwrap(), [item("k", "mine")]);
}

/// The value sits in the last level, under newer tables that span its key.
#[test]
fn a_value_deep_in_the_store_is_erased_too() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("leveldb");
    let key = |k: &str| [b"_https://a.example\x00\x01", k.as_bytes()].concat();
    let mut db = DB::open(&dir, Options::default()).unwrap();
    db.put(&key("m"), b"\x01fixture-session").unwrap();
    for _ in 0..6 {
        db.compact_range(b"\x00", b"\xff").unwrap();
    }
    for value in [b"\x01one", b"\x01two"] {
        db.put(&key("a"), value).unwrap();
        db.put(&key("z"), value).unwrap();
        db.compact_range(b"\x00", b"\x01").unwrap();
    }
    db.close().unwrap();
    drop(db);
    assert!(!holding(&dir, "fixture-session").is_empty());
    assert_eq!(delete(&dir, &[key("m")]).unwrap(), 1);
    assert_eq!(holding(&dir, "fixture-session"), [] as [PathBuf; 0]);
    assert_eq!(read(&dir).unwrap(), [item("a", "two"), item("z", "two")]);
}

/// A key deleted by an earlier build, or by a wipe that was cut short, is gone
/// but its value is still in a file: wiping again erases it.
#[test]
fn deleting_again_erases_a_value_that_was_left_behind() {
    let (_root, dir) = store();
    let w = write(&dir, &[item("s", "fixture-session")], 1).unwrap();
    let mut db = DB::open(&dir, Options::default()).unwrap();
    db.delete(&w.keys[0]).unwrap();
    db.close().unwrap();
    drop(db);
    assert!(!holding(&dir, "fixture-session").is_empty());
    assert_eq!(delete(&dir, &w.keys).unwrap(), 0);
    assert_eq!(holding(&dir, "fixture-session"), [] as [PathBuf; 0]);
    assert_eq!(read(&dir).unwrap(), [item("k", "v")]);
}

/// The new tables cannot be written: the wipe says so, loses nothing, and
/// finishes once they can.
#[test]
fn a_wipe_that_cannot_rewrite_the_store_fails_and_keeps_it() {
    let (_root, dir) = table_store();
    let w = write(&dir, &[item("s", "fixture-session")], 1).unwrap();
    // Folders where its next tables go.
    let blocked: Vec<PathBuf> = (20..60).map(|n| dir.join(format!("{n:06}.ldb"))).collect();
    for p in &blocked {
        std::fs::create_dir(p).unwrap();
    }
    assert!(delete(&dir, &w.keys).is_err());
    for p in &blocked {
        std::fs::remove_dir(p).unwrap();
    }
    assert!(read(&dir).unwrap().contains(&item("k", "v")));
    delete(&dir, &w.keys).unwrap();
    assert_eq!(holding(&dir, "fixture-session"), [] as [PathBuf; 0]);
    assert_eq!(read(&dir).unwrap(), [item("k", "v")]);
}

#[test]
fn an_item_that_would_land_on_another_site_is_refused_and_nothing_is_written() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("leveldb");
    let mut crafted = item("k", "v");
    crafted.origin = "https://bank.example\0\u{1}token".into();
    assert!(write(&dir, &[item("ok", "v"), crafted], 1).is_err());
    assert!(read(&dir).unwrap().is_empty());
}

#[test]
fn an_item_whose_exact_bytes_are_unreadable_is_refused_and_nothing_is_written() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("leveldb");
    let mut bad = item("k", "\u{fffd}");
    bad.value_raw = Some("not base64!".into());
    assert!(write(&dir, &[item("ok", "v"), bad], 1).is_err());
    assert!(read(&dir).unwrap().is_empty());
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    fn mode(p: &Path) -> u32 {
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn a_new_store_is_its_owners_only() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("Local Storage/leveldb");
        write(&dir, &[item("k", "v")], 1).unwrap();
        assert_eq!(mode(&root.path().join("Local Storage")), 0o700);
        assert_eq!(mode(&dir), 0o700);
        for e in std::fs::read_dir(&dir).unwrap() {
            let p = e.unwrap().path();
            assert_eq!(mode(&p), 0o600, "{}", p.display());
        }
    }

    #[test]
    fn a_store_that_is_a_symlink_is_refused() {
        let (root, dir) = store();
        let link = root.path().join("link");
        symlink(&dir, &link).unwrap();
        assert!(read(&link).is_err());
        assert!(write(&link, &[item("new", "x")], 1).is_err());
        assert_eq!(read(&dir).unwrap(), [item("k", "v")]);
    }

    #[test]
    fn a_write_does_not_follow_a_symlink_in_the_store() {
        let root = tempfile::tempdir().unwrap();
        let outside = root.path().join("outside");
        std::fs::write(&outside, "mine").unwrap();
        for name in ["LOG", "LOCK", "CURRENT"] {
            let (_r, dir) = store();
            let member = dir.join(name);
            let _ = std::fs::remove_file(&member);
            symlink(&outside, &member).unwrap();
            let _ = write(&dir, &[item("new", "x")], 1);
            assert_eq!(std::fs::read(&outside).unwrap(), b"mine", "{name}");
        }
    }

    #[test]
    fn a_new_local_state_is_its_owners_only() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("profile/Local State");
        dpapi::ensure_local_state_key(&path, &FakeDpapi, [7; 32]).unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
    }

    /// A browser on Linux holds an fcntl lock, which flock does not see.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_store_a_browser_has_locked_is_refused() {
        use std::os::fd::AsRawFd as _;
        let (_root, dir) = store();
        let held = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.join("LOCK"))
            .unwrap();
        // SAFETY: zero is a valid `flock`; the descriptor is open.
        let rc = unsafe {
            let mut whole: libc::flock = std::mem::zeroed();
            whole.l_type = libc::F_WRLCK as _;
            libc::fcntl(held.as_raw_fd(), libc::F_SETLK, &whole)
        };
        assert_eq!(rc, 0);
        let e = write(&dir, &[item("new", "x")], 1).unwrap_err();
        assert!(e.to_string().contains("close the browser"), "{e}");
    }
}

#[test]
fn a_local_state_that_does_not_parse_is_kept() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("Local State");
    let cut = br#"{"profile":{"last_used":"Def"#;
    std::fs::write(&path, cut).unwrap();
    assert!(dpapi::ensure_local_state_key(&path, &FakeDpapi, [7; 32]).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), cut);
}

#[test]
fn a_local_state_of_another_shape_is_an_error_not_a_panic() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("Local State");
    for json in ["[]", "3", r#"{"os_crypt":"x"}"#] {
        std::fs::write(&path, json).unwrap();
        assert!(dpapi::ensure_local_state_key(&path, &FakeDpapi, [7; 32]).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), json);
    }
}
