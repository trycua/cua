// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! An import never costs the user a file they had: whatever it replaces is
//! back after a wipe, an expiry or a failed import, in whatever order
//! overlapping deliveries go.
//!
//! Hermetic like `import.rs`: a [`FakeHost`] and temp directories only.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use cua_spacesd_teleport::bundle::BundleWriter;
use cua_spacesd_teleport::layout::firefox::{root_for, DEST_PROFILE};
use cua_spacesd_teleport::{
    Delivery, FakeHost, FileOrigin, ImportError, LedgerStore, Platform, Receiver, TransferScope,
    WipeReport,
};

struct Space {
    home: tempfile::TempDir,
    state: tempfile::TempDir,
    ledgers: LedgerStore,
    host: Arc<FakeHost>,
    receiver: Receiver,
}

fn bundle(provider: &str, entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
    let mut writer = BundleWriter::new(Vec::new(), provider, provider, TransferScope::FullProfile);
    for (path, mode, bytes) in entries {
        writer.add_bytes(*path, *mode, bytes).unwrap();
    }
    writer.finish().unwrap()
}

/// A Claude Code bundle whose config, `~/.claude.json`, is `config`.
fn claude(config: &str) -> Vec<u8> {
    bundle(
        "claude-code",
        &[("claude/.claude.json", 0o644, config.as_bytes())],
    )
}

impl Space {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let host = Arc::new(FakeHost::new());
        Self {
            ledgers: LedgerStore::new(state.path().join("ledger")),
            receiver: Receiver::with_host(home.path().to_path_buf(), host.clone()),
            home,
            state,
            host,
        }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.home.path().join(rel)
    }

    fn put(&self, rel: &str, bytes: impl AsRef<[u8]>) {
        let path = self.path(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn text(&self, rel: &str) -> Option<String> {
        std::fs::read_to_string(self.path(rel)).ok()
    }

    fn try_deliver(&self, id: &str, bytes: &[u8], expires_at_ms: u64) -> Result<(), ImportError> {
        let delivery = Delivery {
            ledgers: &self.ledgers,
            import_id: id,
            expires_at_ms,
        };
        self.receiver
            .import_bytes(bytes, "", false, &delivery)
            .map(drop)
    }

    fn deliver(&self, id: &str, bytes: &[u8]) {
        self.try_deliver(id, bytes, 0).unwrap();
    }

    fn try_wipe(&self, id: &str) -> WipeReport {
        self.ledgers
            .wipe_and_forget(id, self.home.path(), &*self.host)
            .unwrap()
            .expect("ledgered")
    }

    fn wipe(&self, id: &str) -> WipeReport {
        let report = self.try_wipe(id);
        assert!(report.complete(), "{report:?}");
        assert!(report.refused.is_empty(), "{report:?}");
        report
    }

    /// Every kept file, of all deliveries.
    fn kept(&self) -> Vec<PathBuf> {
        files_under(&self.state.path().join("ledger/backups"))
    }

    /// Nothing is ledgered or kept any more.
    fn assert_settled(&self) {
        let (ledgers, unreadable) = self.ledgers.list();
        assert!(ledgers.is_empty() && unreadable.is_empty(), "{ledgers:?}");
        assert_eq!(self.kept(), Vec::<PathBuf>::new());
    }
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files_under(&path));
        } else {
            found.push(path);
        }
    }
    found.sort();
    found
}

const CONFIG: &str = ".claude.json";

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o7777
}

#[cfg(unix)]
#[test]
fn a_wipe_restores_content_permissions_and_time_and_deletes_new_files() {
    use std::os::unix::fs::PermissionsExt;
    let s = Space::new();
    s.put(CONFIG, "mine");
    let path = s.path(CONFIG);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
    let file = std::fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(time).unwrap();
    drop(file);
    let marked = xattr::set(&path, "user.cua-test", b"tag").is_ok();

    s.deliver(
        "a",
        &bundle(
            "claude-code",
            &[
                ("claude/.claude.json", 0o604, b"theirs"),
                ("claude/projects/p/new.jsonl", 0o600, b"new"),
            ],
        ),
    );
    assert_eq!(s.text(CONFIG).unwrap(), "theirs");
    // Never as open as the bundle asks for.
    assert_eq!(mode(&path), 0o600);
    // The original is kept in private directories.
    let kept = s.kept();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(std::fs::read(&kept[0]).unwrap(), b"mine");
    assert_eq!(mode(&kept[0]), 0o600);
    for dir in kept[0].ancestors().skip(1).take(3) {
        assert_eq!(mode(dir), 0o700, "{}", dir.display());
    }

    let report = s.wipe("a");
    assert_eq!(report.restored_paths, std::slice::from_ref(&path));
    assert!(!report.removed_paths.contains(&path));
    assert_eq!(s.text(CONFIG).unwrap(), "mine");
    assert_eq!(mode(&path), 0o640);
    assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), time);
    if marked {
        let tag = xattr::get(&path, "user.cua-test").unwrap();
        assert_eq!(tag.as_deref(), Some(&b"tag"[..]));
    }
    assert!(!s.path(".claude").exists(), "what was new is gone");
    s.assert_settled();
}

#[test]
fn an_expiry_restores_too() {
    let s = Space::new();
    s.put(CONFIG, "mine");
    s.try_deliver("a", &claude("theirs"), 1_000).unwrap();
    let (wiped, unreadable) = s.ledgers.sweep_expired(999, s.home.path(), &*s.host);
    assert!(wiped.is_empty() && unreadable.is_empty());
    assert_eq!(s.text(CONFIG).unwrap(), "theirs");
    let (wiped, _) = s.ledgers.sweep_expired(1_000, s.home.path(), &*s.host);
    assert_eq!(wiped.len(), 1);
    assert_eq!(s.text(CONFIG).unwrap(), "mine");
    s.assert_settled();
}

#[test]
fn a_failed_import_restores_and_leaves_an_earlier_delivery_alone() {
    let s = Space::new();
    s.put(CONFIG, "mine");
    s.deliver("a", &claude("first"));
    let mut bytes = bundle(
        "claude-code",
        &[
            ("claude/.claude.json", 0o600, b"second"),
            ("claude/projects/p/one.jsonl", 0o600, b"one"),
            ("claude/projects/p/two.jsonl", 0o600, b"BROKEN-CONTENT"),
        ],
    );
    let needle = b"BROKEN-CONTENT";
    let at = bytes.windows(needle.len()).position(|w| w == needle);
    bytes[at.unwrap()] ^= 0xff;
    // Under a new id, and as a repeated delivery of the earlier import.
    for id in ["b", "a"] {
        let error = s.try_deliver(id, &bytes, 0).unwrap_err();
        assert!(matches!(error, ImportError::Failed(_)), "{error}");
        assert_eq!(s.text(CONFIG).unwrap(), "first");
        assert!(!s.path(".claude/projects").exists());
        assert_eq!(s.kept().len(), 1, "only what `a` replaced");
    }
    s.wipe("a");
    assert_eq!(s.text(CONFIG).unwrap(), "mine");
    s.assert_settled();
}

/// Three deliveries write the same file; whichever order they are wiped in,
/// the live one stays until it is wiped, and the original comes back last.
#[test]
fn stacked_deliveries_can_be_wiped_in_any_order() {
    const ORDERS: [[usize; 3]; 6] = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    let ids = ["a", "b", "c"];
    for original in [Some("mine"), None] {
        for order in ORDERS {
            let s = Space::new();
            if let Some(text) = original {
                s.put(CONFIG, text);
            }
            for id in ids {
                s.deliver(id, &claude(id));
            }
            let mut live = vec![0, 1, 2];
            for wiped in order {
                s.wipe(ids[wiped]);
                live.retain(|n| *n != wiped);
                let expected = live.last().map(|n| ids[*n]).or(original);
                assert_eq!(s.text(CONFIG).as_deref(), expected, "{order:?} {live:?}");
            }
            s.assert_settled();
        }
    }
}

#[test]
fn a_repeated_delivery_keeps_the_original_not_its_own_first_write() {
    let s = Space::new();
    s.put(CONFIG, "mine");
    s.deliver("a", &claude("one"));
    s.deliver("a", &claude("two"));
    assert_eq!(s.kept().len(), 1);
    s.wipe("a");
    assert_eq!(s.text(CONFIG).unwrap(), "mine");
    s.assert_settled();

    // The same with another delivery between the two.
    s.deliver("a", &claude("one"));
    s.deliver("b", &claude("between"));
    s.deliver("a", &claude("two"));
    s.wipe("a");
    assert_eq!(s.text(CONFIG).unwrap(), "between");
    s.wipe("b");
    assert_eq!(s.text(CONFIG).unwrap(), "mine");
    s.assert_settled();
}

#[cfg(unix)]
#[test]
fn a_symlink_on_the_way_or_at_the_end_is_refused() {
    use std::os::unix::fs::symlink;
    let outside = tempfile::tempdir().unwrap();
    let victim = outside.path().join("victim");
    std::fs::write(&victim, b"v").unwrap();
    let dir = outside.path().join("dir");
    std::fs::create_dir(&dir).unwrap();

    let s = Space::new();
    symlink(&victim, s.path(CONFIG)).unwrap();
    let error = s.try_deliver("a", &claude("theirs"), 0).unwrap_err();
    assert!(error.to_string().contains("is a symlink"), "{error}");
    assert_eq!(std::fs::read_link(s.path(CONFIG)).unwrap(), victim);

    let s = Space::new();
    symlink(&dir, s.path(".claude")).unwrap();
    s.try_deliver("a", &claude("theirs"), 0).unwrap_err();
    assert_eq!(std::fs::read_link(s.path(".claude")).unwrap(), dir);
    assert!(s.text(CONFIG).is_none());

    // A dangling one would otherwise create its target.
    let s = Space::new();
    symlink(outside.path().join("new"), s.path(CONFIG)).unwrap();
    s.try_deliver("a", &claude("theirs"), 0).unwrap_err();

    assert_eq!(std::fs::read(&victim).unwrap(), b"v");
    assert_eq!(files_under(outside.path()), [victim]);
    s.assert_settled();
}

/// A destination that became a symlink is not written through, and the
/// original is kept until it can go back.
#[cfg(unix)]
#[test]
fn an_original_that_cannot_go_back_yet_is_not_given_up() {
    let s = Space::new();
    let outside = tempfile::tempdir().unwrap();
    let victim = outside.path().join("victim");
    std::fs::write(&victim, b"v").unwrap();
    s.put(CONFIG, "mine");
    s.deliver("a", &claude("theirs"));
    std::fs::remove_file(s.path(CONFIG)).unwrap();
    std::os::unix::fs::symlink(&victim, s.path(CONFIG)).unwrap();
    let report = s.try_wipe("a");
    assert!(!report.complete());
    assert_eq!(report.refused.len(), 1);
    assert_eq!(std::fs::read(&victim).unwrap(), b"v");
    assert_eq!(s.kept().len(), 1);
    std::fs::remove_file(s.path(CONFIG)).unwrap();
    // The next sweep retries, although the import had no expiry.
    let now = cua_spacesd_teleport::ledger::now_ms();
    let (wiped, _) = s.ledgers.sweep_expired(now, s.home.path(), &*s.host);
    assert_eq!(wiped.len(), 1);
    assert_eq!(s.text(CONFIG).unwrap(), "mine");
    s.assert_settled();
}

/// A kept copy that was tampered with, or replaced by a symlink, is not put
/// in the user's file.
#[cfg(unix)]
#[test]
fn a_damaged_or_linked_backup_is_never_restored() {
    let s = Space::new();
    s.put(CONFIG, "mine");
    s.deliver("a", &claude("theirs"));
    let kept = s.kept().remove(0);
    std::fs::write(&kept, b"other").unwrap();
    assert!(!s.try_wipe("a").complete());
    let elsewhere = s.state.path().join("elsewhere");
    std::fs::write(&elsewhere, b"mine").unwrap();
    std::fs::remove_file(&kept).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &kept).unwrap();
    assert!(!s.try_wipe("a").complete());
    assert_eq!(s.text(CONFIG).unwrap(), "theirs");
    std::fs::remove_file(&kept).unwrap();
    std::fs::write(&kept, b"mine").unwrap();
    s.wipe("a");
    assert_eq!(s.text(CONFIG).unwrap(), "mine");
}

/// Every importer goes through the same door: each replaces files of the user
/// and gives them back.
#[test]
fn every_importer_gives_back_what_it_replaced() {
    let firefox = format!("{}/Profiles/{DEST_PROFILE}", root_for(Platform::current()));
    let ini = format!("{}/profiles.ini", root_for(Platform::current()));
    let chrome = cua_spacesd_teleport::layout::chrome::user_data_dir_for(Platform::current());
    let slack = "electron/Preferences";
    let cases: [(Vec<u8>, Vec<String>); 5] = [
        (
            bundle("firefox", &[("firefox/prefs.js", 0o600, b"theirs")]),
            vec![
                format!("{firefox}/prefs.js"),
                format!("{firefox}/user.js"),
                ini,
            ],
        ),
        (
            bundle("whatsapp", &[("group-shared/a.plist", 0o600, b"theirs")]),
            vec!["Library/Group Containers/group.net.whatsapp.WhatsApp.shared/a.plist".to_owned()],
        ),
        (
            bundle(
                "unity-hub",
                &[("home/.plastic4/tokens.conf", 0o600, b"theirs")],
            ),
            vec![".plastic4/tokens.conf".to_owned()],
        ),
        (
            bundle(
                "chrome",
                &[(".config/google-chrome/Default/Bookmarks", 0o600, b"theirs")],
            ),
            vec![
                format!("{chrome}/Default/Bookmarks"),
                ".cua/teleport/signed-in-browser.json".to_owned(),
            ],
        ),
        (
            bundle("slack", &[(slack, 0o600, b"theirs")]),
            vec![format!(
                "{}/Preferences",
                cua_spacesd_teleport::layout::electron::profile_dir(
                    &cua_spacesd_teleport::layout::electron::SLACK,
                    Platform::current()
                )
            )],
        ),
    ];
    for (bytes, paths) in cases {
        // Slack and Unity Hub look for a running app; none is found.
        let s = Space::new();
        for path in &paths {
            s.put(path, "mine");
        }
        s.deliver("a", &bytes);
        for path in &paths {
            assert_ne!(s.text(path).unwrap(), "mine", "{path}");
        }
        s.wipe("a");
        for path in &paths {
            assert_eq!(s.text(path).unwrap(), "mine", "{path}");
        }
        assert_eq!(files_under(s.home.path()).len(), paths.len());
        s.assert_settled();
    }
}

/// A LevelDB directory is one store: the user's goes away and comes back as a
/// whole, without files of the delivered one left between them.
#[test]
fn a_leveldb_directory_is_swapped_as_a_whole() {
    let dir = format!(
        "{}/IndexedDB/x.leveldb",
        cua_spacesd_teleport::layout::electron::profile_dir(
            &cua_spacesd_teleport::layout::electron::SLACK,
            Platform::current()
        )
    );
    let theirs = |log: &str| {
        let log = format!("electron/IndexedDB/x.leveldb/{log}");
        bundle(
            "slack",
            &[
                (&log, 0o600, b"their log"),
                ("electron/IndexedDB/x.leveldb/CURRENT", 0o600, b"MANIFEST-3"),
                ("electron/IndexedDB/x.leveldb/MANIFEST-3", 0o600, b"their"),
            ],
        )
    };
    let mine = [
        ("CURRENT", "MANIFEST-1"),
        ("MANIFEST-1", "my manifest"),
        ("000005.ldb", "my values"),
    ];
    let names = |s: &Space| -> Vec<String> {
        let files = files_under(&s.path(&dir));
        let names = files.iter().map(|f| f.file_name().unwrap());
        names.map(|n| n.to_string_lossy().into_owned()).collect()
    };
    for order in [["a", "b"], ["b", "a"]] {
        let s = Space::new();
        for (name, text) in mine {
            s.put(&format!("{dir}/{name}"), text);
        }
        s.deliver("a", &theirs("000007.log"));
        assert_eq!(names(&s), ["000007.log", "CURRENT", "MANIFEST-3"]);
        // The app compacts its store while it runs.
        s.put(&format!("{dir}/000009.ldb"), "app");
        s.deliver("b", &theirs("000008.log"));
        assert_eq!(names(&s), ["000008.log", "CURRENT", "MANIFEST-3"]);
        s.put(&format!("{dir}/000010.ldb"), "app");
        s.wipe(order[0]);
        if order[0] == "a" {
            assert_eq!(
                names(&s),
                ["000008.log", "000010.ldb", "CURRENT", "MANIFEST-3"],
                "the live delivery is untouched"
            );
        }
        s.wipe(order[1]);
        assert_eq!(names(&s), ["000005.ldb", "CURRENT", "MANIFEST-1"]);
        for (name, text) in mine {
            assert_eq!(s.text(&format!("{dir}/{name}")).unwrap(), text);
        }
        s.assert_settled();
    }
}

/// A database comes back with its own write-ahead log, never with one of the
/// delivered database beside it.
#[test]
fn a_sqlite_database_is_swapped_with_its_log() {
    let profile = format!("{}/Profiles/{DEST_PROFILE}", root_for(Platform::current()));
    let db = format!("{profile}/places.sqlite");
    let log = format!("{db}-wal");
    let theirs = bundle(
        "firefox",
        &[("firefox/places.sqlite", 0o600, b"SQLite format 3\0theirs")],
    );
    for order in [["a", "b"], ["b", "a"]] {
        let s = Space::new();
        s.put(&db, b"SQLite format 3\0mine");
        s.put(&log, "my log");
        s.deliver("a", &theirs);
        assert!(s.text(&log).is_none(), "not applied to the new database");
        s.deliver("b", &theirs);
        s.put(&log, "their log");
        s.wipe(order[0]);
        if order[0] == "a" {
            assert_eq!(s.text(&log).unwrap(), "their log");
        }
        s.wipe(order[1]);
        assert_eq!(s.text(&db).unwrap(), "SQLite format 3\0mine");
        assert_eq!(s.text(&log).unwrap(), "my log");
        s.assert_settled();
    }
}

/// Files that only look like parts of a store are the user's own, whatever is
/// replaced beside them.
#[test]
fn files_named_like_parts_of_a_store_are_not_mistaken_for_one() {
    let dir = "Library/Group Containers/group.net.whatsapp.WhatsApp.shared/d";
    let deliver = |s: &Space, id: &str, names: &[&str]| {
        let paths: Vec<String> = names
            .iter()
            .map(|n| format!("group-shared/d/{n}"))
            .collect();
        let entries = paths.iter().map(|p| (&**p, 0o600, id.as_bytes()));
        s.deliver(id, &bundle("whatsapp", &entries.collect::<Vec<_>>()));
    };
    let mine = ["x", "x-journal", "CURRENT", "notes", "7.log"];
    for order in [["a", "b"], ["b", "a"]] {
        let s = Space::new();
        for name in mine {
            s.put(&format!("{dir}/{name}"), name);
        }
        deliver(&s, "a", &["x", "CURRENT"]);
        deliver(&s, "b", &["x", "x-journal", "CURRENT", "notes", "7.log"]);
        for id in order {
            s.wipe(id);
        }
        for name in mine {
            assert_eq!(s.text(&format!("{dir}/{name}")).as_deref(), Some(name));
        }
        // A new LevelDB beside unrelated files.
        deliver(&s, "a", &["MANIFEST-1", "CURRENT"]);
        assert_eq!(s.text(&format!("{dir}/notes")).as_deref(), Some("notes"));
        s.wipe("a");
        for name in mine {
            assert_eq!(s.text(&format!("{dir}/{name}")).as_deref(), Some(name));
        }
        s.assert_settled();
    }
}

fn cookies(host: &str) -> Vec<u8> {
    use cua_teleport_bundle::cookies::{serialize, CookieItem, COOKIES_ENTRY};
    let item = CookieItem {
        host_key: host.into(),
        name: "sid".into(),
        value: b"v".to_vec(),
        path: "/".into(),
        expires_utc: 0,
        is_secure: true,
        is_httponly: true,
        samesite: 0,
        extra: Default::default(),
    };
    bundle("firefox", &[(COOKIES_ENTRY, 0o600, &serialize(&[item]))])
}

fn cookie_hosts(db: &Path) -> Vec<String> {
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut rows = conn
        .prepare("SELECT host FROM moz_cookies ORDER BY host")
        .unwrap();
    let hosts = rows.query_map([], |r| r.get(0)).unwrap();
    hosts.map(Result::unwrap).collect()
}

fn firefox_cookies(s: &Space) -> PathBuf {
    s.path(root_for(Platform::current()))
        .join("Profiles")
        .join(DEST_PROFILE)
        .join("cookies.sqlite")
}

/// The first delivery created the store, the second added to it: wiping the
/// first must not take the second one's session along.
#[test]
fn a_store_two_deliveries_share_goes_with_the_last_of_them() {
    let s = Space::new();
    let db = firefox_cookies(&s);
    s.deliver("a", &cookies("a.example"));
    s.deliver("b", &cookies("b.example"));
    s.wipe("a");
    assert_eq!(cookie_hosts(&db), ["b.example"]);
    s.wipe("b");
    assert!(!db.exists());
    s.assert_settled();
}

/// A delivery that merged into the user's store is wiped while a later one has
/// replaced that store: its session must not come back with the original.
#[test]
fn a_wiped_session_does_not_return_with_the_store_it_was_in() {
    let s = Space::new();
    let db = firefox_cookies(&s);
    // The user's own database: the delivery that made it is forgotten.
    s.deliver("setup", &cookies("mine.example"));
    s.ledgers.remove("setup").unwrap();
    s.deliver("a", &cookies("a.example"));
    assert_eq!(cookie_hosts(&db), ["a.example", "mine.example"]);
    s.deliver(
        "b",
        &bundle(
            "firefox",
            &[("firefox/cookies.sqlite", 0o600, b"SQLite format 3\0whole")],
        ),
    );
    s.wipe("a");
    assert_eq!(std::fs::read(&db).unwrap(), b"SQLite format 3\0whole");
    s.wipe("b");
    assert_eq!(cookie_hosts(&db), ["mine.example"]);
}

fn legacy_v1_json(import_id: &str, file: &Path) -> String {
    serde_json::json!({
        "version": 1, "import_id": import_id, "provider": "claude-code",
        "files": [file], "directories": [], "keychain_items": [],
        "expires_at_ms": 0, "imported_at_ms": 1,
    })
    .to_string()
}

/// Ledgers written before files had an origin still wipe, and a new delivery
/// on top of them stacks.
#[test]
fn ledgers_from_an_older_version_are_adopted() {
    let s = Space::new();
    let old = LedgerStore::new(s.state.path().join("old"));
    s.put(CONFIG, "old session");
    std::fs::create_dir(old.root()).unwrap();
    std::fs::write(old.path_for("old"), legacy_v1_json("old", &s.path(CONFIG))).unwrap();
    s.ledgers.adopt(old.root()).unwrap();
    assert!(old.list().0.is_empty());
    let ledger = s.ledgers.read("old").unwrap().unwrap();
    assert_eq!(ledger.files[0].origin, FileOrigin::Created);
    s.deliver("new", &claude("new session"));
    s.wipe("old");
    assert_eq!(s.text(CONFIG).unwrap(), "new session");
    s.wipe("new");
    assert!(s.text(CONFIG).is_none());
    s.assert_settled();
}

/// Adopting ignores a missing legacy directory and refuses non-directories,
/// self-aliases, symlinks to the active store, and foreign-owned roots without
/// deleting active ledgers.
#[test]
fn adopt_rejects_non_dir_self_and_symlinked_root() {
    let s = Space::new();
    // Missing legacy root is a no-op.
    s.ledgers.adopt(&s.state.path().join("missing")).unwrap();

    // Non-directory legacy root is rejected and untouched.
    let not_dir = s.state.path().join("not-a-dir");
    std::fs::write(&not_dir, b"keep").unwrap();
    assert!(s.ledgers.adopt(&not_dir).is_err());
    assert_eq!(std::fs::read(&not_dir).unwrap(), b"keep");

    // Seed an active ledger and verify self-adoption cannot delete it.
    s.put(CONFIG, "mine");
    s.deliver("active", &claude("theirs"));
    assert!(s.ledgers.adopt(s.ledgers.root()).is_err());
    assert!(s.ledgers.read("active").unwrap().is_some());

    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, MetadataExt};

        // Direct symlink old -> self.root must be rejected and preserve active.
        let link = s.state.path().join("old-link");
        symlink(s.ledgers.root(), &link).unwrap();
        assert!(s.ledgers.adopt(&link).is_err());
        assert!(s.ledgers.read("active").unwrap().is_some());
        assert_eq!(std::fs::read_link(&link).unwrap(), s.ledgers.root());

        // Symlinked parent reaching self.root must be caught by (dev, ino).
        let parent_link = s.state.path().join("state-alias");
        symlink(s.state.path(), &parent_link).unwrap();
        let aliased_self = parent_link.join("ledger");
        assert!(s.ledgers.adopt(&aliased_self).is_err());
        assert!(s.ledgers.read("active").unwrap().is_some());

        // A store whose own root is a symlink to old must also be refused.
        let real_old = LedgerStore::new(s.state.path().join("real-old"));
        std::fs::create_dir(real_old.root()).unwrap();
        std::fs::write(
            real_old.path_for("v1"),
            legacy_v1_json("v1", &s.path(CONFIG)),
        )
        .unwrap();
        let linked_root = s.state.path().join("root-link");
        symlink(real_old.root(), &linked_root).unwrap();
        let linked_store = LedgerStore::new(&linked_root);
        assert!(linked_store.adopt(real_old.root()).is_err());
        assert!(real_old.read("v1").unwrap().is_some());

        // Directory owned by another uid is rejected when running unprivileged.
        // SAFETY: geteuid has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        let foreign = Path::new("/var/empty");
        if euid != 0
            && std::fs::symlink_metadata(foreign)
                .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink() && m.uid() != euid)
        {
            let err = s.ledgers.adopt(foreign).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err}");
        }
    }

    s.wipe("active");
    assert_eq!(s.text(CONFIG).unwrap(), "mine");
    s.assert_settled();
}

/// Adopting refuses symlinked `.json` entries and FIFOs without reading or
/// removing them, while still leaving legitimate targets intact.
#[cfg(unix)]
#[test]
fn adopt_rejects_symlinked_and_fifo_entries() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    let s = Space::new();
    let old = LedgerStore::new(s.state.path().join("old"));
    std::fs::create_dir(old.root()).unwrap();

    // Symlinked .json pointing at a valid legacy ledger outside old.
    let outside = tempfile::tempdir().unwrap();
    let victim = outside.path().join("victim.json");
    let victim_json = legacy_v1_json("forged", &s.path(CONFIG));
    std::fs::write(&victim, &victim_json).unwrap();
    let link_entry = old.path_for("forged");
    symlink(&victim, &link_entry).unwrap();

    assert!(s.ledgers.adopt(old.root()).is_err());
    assert!(s.ledgers.read("forged").unwrap().is_none());
    assert_eq!(std::fs::read_link(&link_entry).unwrap(), victim);
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), victim_json);

    // Direct remove also refuses a symlinked ledger entry.
    assert!(old.remove("forged").is_err());
    assert_eq!(std::fs::read_link(&link_entry).unwrap(), victim);
    std::fs::remove_file(&link_entry).unwrap();

    // A FIFO named like a ledger must be rejected immediately without blocking.
    let fifo = old.path_for("pipe");
    let c_fifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: c_fifo is a valid NUL-terminated path for mkfifo.
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
    assert!(s.ledgers.adopt(old.root()).is_err());
    assert!(s.ledgers.read("pipe").unwrap().is_none());
    assert!(std::fs::symlink_metadata(&fifo).is_ok());
    std::fs::remove_file(&fifo).unwrap();

    // A legitimate v1 ledger still adopts cleanly once bad entries are gone.
    s.put(CONFIG, "legacy");
    std::fs::write(
        old.path_for("legit"),
        legacy_v1_json("legit", &s.path(CONFIG)),
    )
    .unwrap();
    s.ledgers.adopt(old.root()).unwrap();
    assert!(s.ledgers.read("legit").unwrap().is_some());
    assert!(old.list().0.is_empty());
    s.wipe("legit");
    assert!(s.text(CONFIG).is_none());
    s.assert_settled();
}
