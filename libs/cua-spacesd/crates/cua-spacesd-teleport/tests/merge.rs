// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! An import merges its cookies, logins and localStorage values into stores
//! the user has already. None of the user's own is lost to that: what an item
//! replaced is back after a wipe, in whatever order overlapping deliveries
//! go, and what only looks like it stays.
//!
//! Hermetic like `import.rs`: a [`FakeHost`] and temp directories only.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use cua_spacesd_teleport::bundle::BundleWriter;
use cua_spacesd_teleport::layout::chrome::user_data_dir_for;
use cua_spacesd_teleport::layout::firefox::{root_for, DEST_PROFILE};
use cua_spacesd_teleport::{
    Delivery, FakeHost, HostOutput, LedgerStore, Platform, Receiver, TransferScope,
};
use cua_teleport_bundle::cookies::{CookieItem, COOKIES_ENTRY};
use cua_teleport_bundle::local_storage::{LocalStorageItem, LOCAL_STORAGE_ENTRY};
use cua_teleport_bundle::logins::{LoginItem, LOGINS_ENTRY};
use rusqlite::Connection;

struct Space {
    home: tempfile::TempDir,
    _state: tempfile::TempDir,
    ledgers: LedgerStore,
    host: Arc<FakeHost>,
    receiver: Receiver,
}

impl Space {
    /// Every Keychain command (macOS) succeeds; no app is running.
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let host = FakeHost::new()
            .with_home(home.path())
            .with_responder(|_| Ok(HostOutput::ok("")));
        Self::with_host(home, host)
    }

    fn with_host(home: tempfile::TempDir, host: FakeHost) -> Self {
        let state = tempfile::tempdir().unwrap();
        let host = Arc::new(host);
        Self {
            ledgers: LedgerStore::new(state.path().join("ledger")),
            receiver: Receiver::with_host(home.path().to_path_buf(), host.clone()),
            home,
            _state: state,
            host,
        }
    }

    fn chrome(&self) -> PathBuf {
        let profile = self
            .home
            .path()
            .join(user_data_dir_for(Platform::current()));
        let profile = profile.join("Default");
        std::fs::create_dir_all(&profile).unwrap();
        profile
    }

    fn firefox(&self) -> PathBuf {
        let root = self.home.path().join(root_for(Platform::current()));
        let profile = root.join("Profiles").join(DEST_PROFILE);
        std::fs::create_dir_all(&profile).unwrap();
        profile
    }

    fn deliver(&self, id: &str, provider: &str, entry: &str, bytes: &[u8]) {
        let mut writer =
            BundleWriter::new(Vec::new(), provider, provider, TransferScope::FullProfile);
        writer.add_bytes(entry, 0o600, bytes).unwrap();
        let delivery = Delivery {
            ledgers: &self.ledgers,
            import_id: id,
            expires_at_ms: 0,
        };
        self.receiver
            .import_bytes(&writer.finish().unwrap(), "", false, &delivery)
            .unwrap();
    }

    fn wipe(&self, id: &str) {
        let report = self
            .ledgers
            .wipe_and_forget(id, self.home.path(), &*self.host)
            .unwrap()
            .expect("ledgered");
        assert!(report.complete() && report.refused.is_empty(), "{report:?}");
    }
}

fn cookie(value: &str) -> CookieItem {
    CookieItem {
        host_key: ".site.example".into(),
        name: "session".into(),
        value: value.as_bytes().to_vec(),
        path: "/".into(),
        expires_utc: 0,
        is_secure: true,
        is_httponly: true,
        samesite: 1,
        extra: Default::default(),
    }
}

fn cookies(value: &str) -> Vec<u8> {
    cua_teleport_bundle::cookies::serialize(&[cookie(value)])
}

/// A Chrome's `Cookies` with the user's own session, and the same cookie
/// partitioned under another site.
fn my_chrome_cookies(profile: &Path) -> PathBuf {
    let db = profile.join("Cookies");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE cookies (creation_utc INTEGER NOT NULL, host_key TEXT NOT NULL,
           top_frame_site_key TEXT NOT NULL, name TEXT NOT NULL, value TEXT NOT NULL,
           encrypted_value BLOB NOT NULL, path TEXT NOT NULL, expires_utc INTEGER NOT NULL,
           is_secure INTEGER NOT NULL, is_httponly INTEGER NOT NULL,
           has_cross_site_ancestor INTEGER NOT NULL, source_scheme INTEGER NOT NULL,
           source_port INTEGER NOT NULL, later_chrome TEXT NOT NULL DEFAULT '');
         CREATE UNIQUE INDEX cookies_unique_index ON cookies(host_key, top_frame_site_key,
           has_cross_site_ancestor, name, path, source_scheme, source_port);
         INSERT INTO cookies VALUES
           (7, '.site.example', '', 'session', '', x'0102ff', '/', 9, 1, 0, 0, 0, -1, 'mine'),
           (8, '.site.example', 'https://top.example', 'session', '', x'0304', '/', 9, 1, 0, 1, 2,
            443, 'mine too');",
    )
    .unwrap();
    db
}

/// Every row of `table`, whole.
fn rows(db: &Path, table: &str) -> Vec<Vec<rusqlite::types::Value>> {
    let conn = Connection::open(db).unwrap();
    let mut all = conn.prepare(&format!("SELECT * FROM {table}")).unwrap();
    let count = all.column_count();
    let row = |r: &rusqlite::Row<'_>| (0..count).map(|i| r.get(i)).collect();
    let mut found: Vec<Vec<_>> = all
        .query_map([], row)
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    found.sort_by_key(|row| format!("{row:?}"));
    found
}

#[test]
fn a_cookie_the_user_had_is_back_after_the_wipe() {
    let s = Space::new();
    let db = my_chrome_cookies(&s.chrome());
    let mine = rows(&db, "cookies");
    s.deliver("a", "chrome", COOKIES_ENTRY, &cookies("theirs"));
    let merged = rows(&db, "cookies");
    assert_eq!(
        merged.len(),
        2,
        "one is replaced, the partitioned one is not"
    );
    assert_ne!(merged, mine);
    // What was replaced is on record, but not for a log.
    assert!(!format!("{:?}", s.ledgers.list().0).contains("0102ff"));
    s.wipe("a");
    assert_eq!(rows(&db, "cookies"), mine);
}

#[test]
fn deliveries_of_one_cookie_can_be_wiped_in_any_order() {
    for order in [
        ["a", "b", "c"],
        ["c", "b", "a"],
        ["b", "a", "c"],
        ["b", "c", "a"],
    ] {
        let s = Space::new();
        let db = my_chrome_cookies(&s.chrome());
        let mut states = vec![rows(&db, "cookies")];
        for id in ["a", "b", "c"] {
            s.deliver(id, "chrome", COOKIES_ENTRY, &cookies(id));
            states.push(rows(&db, "cookies"));
        }
        let mut live = vec!["a", "b", "c"];
        for id in order {
            s.wipe(id);
            live.retain(|l| *l != id);
            let newest = live.last().map_or(0, |l| 1 + "abc".find(l).unwrap());
            assert!(
                rows(&db, "cookies") == states[newest],
                "after {id} of {order:?}: not the state {newest}"
            );
        }
    }
}

#[test]
fn a_repeated_delivery_still_knows_what_the_first_one_replaced() {
    let s = Space::new();
    let db = my_chrome_cookies(&s.chrome());
    let mine = rows(&db, "cookies");
    s.deliver("a", "chrome", COOKIES_ENTRY, &cookies("first"));
    s.deliver("a", "chrome", COOKIES_ENTRY, &cookies("second"));
    s.wipe("a");
    assert_eq!(rows(&db, "cookies"), mine);
}

/// Signed out since: the wipe does not sign the user in to anything again.
#[test]
fn a_cookie_that_is_gone_stays_gone() {
    let s = Space::new();
    let db = my_chrome_cookies(&s.chrome());
    s.deliver("a", "chrome", COOKIES_ENTRY, &cookies("theirs"));
    let conn = Connection::open(&db).unwrap();
    conn.execute("DELETE FROM cookies WHERE top_frame_site_key = ''", [])
        .unwrap();
    drop(conn);
    let left = rows(&db, "cookies");
    s.wipe("a");
    assert_eq!(rows(&db, "cookies"), left);
}

/// `b` merged into the database `a` had put in place of the user's. That one
/// goes with `a`, so there is nothing of `b` left to take out, and least of all
/// from the user's own.
#[test]
fn a_store_that_comes_back_is_not_changed_by_deliveries_into_the_other_one() {
    for (order, over) in [(["a", "b"], false), (["a", "b"], true), (["b", "a"], true)] {
        let s = Space::new();
        let db = my_chrome_cookies(&s.chrome());
        let mine = rows(&db, "cookies");
        let other = tempfile::tempdir().unwrap();
        let theirs = std::fs::read(my_chrome_cookies(other.path())).unwrap();
        let entry = ".config/google-chrome/Default/Cookies";
        s.deliver("a", "chrome", entry, &theirs);
        s.deliver("b", "chrome", COOKIES_ENTRY, &cookies("b"));
        if over {
            s.deliver("c", "chrome", entry, &theirs);
        }
        for id in order {
            s.wipe(id);
        }
        if over {
            s.wipe("c");
        }
        assert_eq!(rows(&db, "cookies"), mine, "{order:?}, {over}");
    }
}

#[test]
fn a_saved_login_the_user_had_is_back_after_the_wipe() {
    let s = Space::new();
    let db = s.chrome().join("Login Data");
    let conn = Connection::open(&db).unwrap();
    // The second one is of another form of the site, the note belongs to the
    // first.
    conn.execute_batch(
        "CREATE TABLE logins (origin_url VARCHAR NOT NULL, action_url VARCHAR,
           username_element VARCHAR, username_value VARCHAR, password_element VARCHAR,
           password_value BLOB, signon_realm VARCHAR NOT NULL, date_created INTEGER NOT NULL,
           blacklisted_by_user INTEGER NOT NULL, scheme INTEGER NOT NULL, times_used INTEGER,
           id INTEGER PRIMARY KEY AUTOINCREMENT,
           UNIQUE (origin_url, username_element, username_value, password_element, signon_realm));
         CREATE TABLE password_notes (id INTEGER PRIMARY KEY,
           parent_id INTEGER REFERENCES logins ON DELETE CASCADE, value BLOB);
         INSERT INTO logins VALUES ('https://site.example', 'https://site.example/in', '', 'me',
           '', x'01', 'https://site.example/', 5, 0, 0, 12, 1);
         INSERT INTO logins VALUES ('https://site.example', 'https://site.example/in', 'user', 'me',
           'pw', x'02', 'https://site.example/', 6, 0, 0, 13, 2);
         INSERT INTO password_notes VALUES (1, 1, x'03');",
    )
    .unwrap();
    drop(conn);
    let (mine, notes) = (rows(&db, "logins"), rows(&db, "password_notes"));
    let logins = cua_teleport_bundle::logins::serialize(&[LoginItem {
        origin: "https://site.example".into(),
        username: "me".into(),
        password: b"theirs".to_vec(),
        signon_realm: "https://site.example/".into(),
    }]);
    s.deliver("a", "chrome", LOGINS_ENTRY, &logins);
    assert_ne!(rows(&db, "logins"), mine);
    s.wipe("a");
    assert_eq!(rows(&db, "logins"), mine);
    assert_eq!(rows(&db, "password_notes"), notes);
}

#[test]
fn a_local_storage_value_the_user_had_is_back_after_the_wipe() {
    let value = |key: &str, value: &str| LocalStorageItem {
        origin: "https://site.example".into(),
        key: key.into(),
        value: value.into(),
        key_raw: None,
        value_raw: None,
    };
    let theirs = |id: &str| {
        cua_teleport_bundle::local_storage::serialize(&[value("token", id), value("new", id)])
    };
    for order in [["a", "b"], ["b", "a"]] {
        let s = Space::new();
        let store = cua_chromium_storage::store_dir(&s.chrome());
        let mine = [value("theme", "dark"), value("token", "mine")];
        cua_chromium_storage::write(&store, &mine, 1).unwrap();
        s.deliver("a", "chrome", LOCAL_STORAGE_ENTRY, &theirs("a"));
        s.deliver("b", "chrome", LOCAL_STORAGE_ENTRY, &theirs("b"));
        s.wipe(order[0]);
        let live = value("token", order[1]);
        assert!(cua_chromium_storage::read(&store).unwrap().contains(&live));
        s.wipe(order[1]);
        assert!(cua_chromium_storage::read(&store).unwrap() == mine);
    }
}

/// Firefox before schema 16: another `user_version` and expiries in seconds.
#[test]
fn a_firefox_keeps_its_cookies_and_the_schema_they_are_in() {
    let s = Space::new();
    let db = s.firefox().join("cookies.sqlite");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "PRAGMA user_version = 15;
         CREATE TABLE moz_cookies (id INTEGER PRIMARY KEY, originAttributes TEXT NOT NULL DEFAULT '',
           name TEXT, value TEXT, host TEXT, path TEXT, expiry INTEGER, lastAccessed INTEGER,
           creationTime INTEGER, isSecure INTEGER, isHttpOnly INTEGER,
           inBrowserElement INTEGER DEFAULT 0, sameSite INTEGER DEFAULT 0,
           schemeMap INTEGER DEFAULT 0, isPartitionedAttributeSet INTEGER DEFAULT 0,
           CONSTRAINT moz_uniqueid UNIQUE (name, host, path, originAttributes));
         INSERT INTO moz_cookies (originAttributes, name, value, host, path, expiry) VALUES
           ('', 'session', 'mine', '.site.example', '/', 1900000000),
           ('^userContextId=2', 'session', 'my work', '.site.example', '/', 1900000000);",
    )
    .unwrap();
    drop(conn);
    let mine = rows(&db, "moz_cookies");
    let mut theirs = cookie("theirs");
    theirs.expires_utc = 11_644_473_600_000_000 + 1_900_000_001_000_000;
    let theirs = cua_teleport_bundle::cookies::serialize(&[theirs]);
    s.deliver("a", "firefox", COOKIES_ENTRY, &theirs);
    let conn = Connection::open(&db).unwrap();
    let version = || -> i64 {
        conn.query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(version(), 15, "Firefox migrates its rows by this");
    let expiry: i64 = conn
        .query_row(
            "SELECT expiry FROM moz_cookies WHERE value = 'theirs'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(expiry, 1_900_000_001, "seconds, like the others");
    s.wipe("a");
    assert_eq!(rows(&db, "moz_cookies"), mine);
}

/// The browser has one key for all its sessions, which the first delivery made:
/// without it the second one's cookies cannot be read any more.
#[cfg(target_os = "macos")]
#[test]
fn the_key_of_a_live_session_outlives_the_delivery_that_made_it() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let home = tempfile::tempdir().unwrap();
    let keychains = home.path().join("Library/Keychains");
    std::fs::create_dir_all(&keychains).unwrap();
    std::fs::write(keychains.join("cua.keychain-db"), b"").unwrap();
    let installed = AtomicBool::new(false);
    let host = FakeHost::new()
        .with_home(home.path())
        .with_responder(move |c| {
            let has = |arg: &str| c.args.iter().any(|a| a == arg);
            if has("-i") {
                installed.store(true, Ordering::SeqCst);
            }
            Ok(match has("find-generic-password") && has("-w") {
                true if installed.load(Ordering::SeqCst) => HostOutput::ok("the-key\n"),
                true => HostOutput::failed(),
                false => HostOutput::ok(""),
            })
        });
    let s = Space::with_host(home, host);
    my_chrome_cookies(&s.chrome());
    s.deliver("a", "chrome", COOKIES_ENTRY, &cookies("a"));
    s.deliver("b", "chrome", COOKIES_ENTRY, &cookies("b"));
    let removals = || {
        let calls = s.host.calls();
        let remove = |a: &String| a == "delete-generic-password";
        calls.iter().filter(|c| c.args.iter().any(remove)).count()
    };
    let before = removals();
    s.wipe("a");
    assert_eq!(removals(), before, "the key is still needed");
    s.wipe("b");
    assert_eq!(removals(), before + 1, "and goes with the last session");
}
