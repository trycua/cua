// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Installing Keyvault items into a Firefox profile: cookies into
//! `cookies.sqlite` (`moz_cookies`, schema 16), localStorage into
//! `storage/default/<origin>/ls/data.sqlite`, saved logins into `logins.json`
//! encrypted under the profile's own `key4.db` login key.
//!
//! The destination Firefox is not running (the import launches it after).
//!
//! Logins and localStorage values share their stores with the user's own and
//! with other deliveries, so they are undone one by one. The import ledger
//! names each write; what the write replaced is kept in the profile's undo
//! log ([`UndoLog`]), as one stack of writes per item. Taking back the newest
//! write puts the replaced value back. Taking back an older one leaves the
//! current value alone and hands the replaced value to the write above it, so
//! deliveries can be wiped in any order.

use std::collections::BTreeMap;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use cua_teleport_bundle::cookies::CookieItem;
use cua_teleport_bundle::firefox_nss::{self, LoginKey};
use cua_teleport_bundle::local_storage::LocalStorageItem;
use cua_teleport_bundle::logins::LoginItem;

use crate::ledger::{
    ensure_private_db, probe, write_private_atomic, CookieRowRef, FirefoxItemRef, ImportRecord,
    ItemRef,
};
use crate::rows::Merger;
use crate::{Result, TeleportError};

const CHROME_EPOCH_OFFSET_MICROS: i64 = 11_644_473_600_000_000;
const COOKIES_SCHEMA_VERSION: i64 = 16;
/// The first schema with `expiry` in milliseconds; it was in seconds.
const MILLISECONDS_SCHEMA_VERSION: i64 = 16;

fn perr(m: impl std::fmt::Display) -> TeleportError {
    TeleportError::Provider(m.to_string())
}

const LOGINS: &str = "logins.json";
/// Firefox's own copy of `logins.json`, read back when that one is missing.
const LOGINS_BACKUP: &str = "logins-backup.json";
const UNDO_LOG: &str = ".cua-teleport-undo.json";

/// The length of the only kind of key [`firefox_nss::encrypt_sdr`] writes with.
const TDES_KEY_LEN: usize = 24;

/// Held while a profile's stores and undo log change, so an import and a
/// wipe on different threads never interleave.
static PROFILE_WRITES: Mutex<()> = Mutex::new(());

fn profile_writes() -> MutexGuard<'static, ()> {
    PROFILE_WRITES.lock().unwrap_or_else(|e| e.into_inner())
}

/// The stores whose items are ledgered one by one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StoreKind {
    /// `logins.json`, keyed by `guid`.
    Logins,
    /// An origin's `ls/data.sqlite`, keyed by storage key.
    LocalStorage,
}

impl StoreKind {
    /// The kind of a profile-relative store path; `None` for anything else.
    pub(crate) fn of(store: &Path) -> Option<Self> {
        let parts: Option<Vec<&str>> = store
            .components()
            .map(|c| match c {
                Component::Normal(part) => part.to_str(),
                _ => None,
            })
            .collect();
        match parts?.as_slice() {
            [LOGINS] => Some(Self::Logins),
            ["storage", "default", _, "ls", "data.sqlite"] => Some(Self::LocalStorage),
            _ => None,
        }
    }
}

/// What imports replaced in a profile's stores, kept in the profile (0600)
/// for as long as an import that wrote there can still be wiped.
#[derive(Default, Serialize, Deserialize)]
struct UndoLog {
    /// By profile-relative store path.
    stores: BTreeMap<String, StoreUndo>,
}

#[derive(Default, Serialize, Deserialize)]
struct StoreUndo {
    /// An import created the store, so it goes once nothing is left in it.
    created: bool,
    /// The writes to each item, oldest first.
    items: BTreeMap<String, Vec<UndoWrite>>,
}

#[derive(Serialize, Deserialize)]
struct UndoWrite {
    id: String,
    /// The item before this write; `None` when there was none.
    prior: Option<Value>,
}

impl UndoLog {
    fn load(profile: &Path) -> io::Result<Self> {
        Ok(match read_regular(&profile.join(UNDO_LOG))? {
            Some(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| invalid(format!("{UNDO_LOG} is not valid: {e}")))?,
            None => Self::default(),
        })
    }

    fn save(&self, profile: &Path) -> io::Result<()> {
        let path = profile.join(UNDO_LOG);
        if self.stores.is_empty() {
            return match std::fs::remove_file(&path) {
                Err(e) if !is_missing(&e) => Err(e),
                _ => Ok(()),
            };
        }
        write_private_atomic(&path, &serde_json::to_vec(self)?)
    }

    fn store(&mut self, store: &Path) -> &mut StoreUndo {
        self.stores.entry(store_name(store)).or_default()
    }
}

impl StoreUndo {
    fn push(&mut self, item: &FirefoxItemRef, prior: Option<Value>) {
        self.items
            .entry(item.key.clone())
            .or_default()
            .push(UndoWrite {
                id: item.write_id.clone(),
                prior,
            });
    }
}

fn store_name(store: &Path) -> String {
    let parts: Vec<_> = store
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect();
    parts.join("/")
}

fn invalid(why: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// A ledger entry for a write that is about to happen.
fn item_ref(profile: &Path, store: &Path, key: &str, written: &[u8]) -> FirefoxItemRef {
    let mut id = [0u8; 16];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut id);
    FirefoxItemRef {
        profile: profile.to_path_buf(),
        store: store.to_path_buf(),
        key: key.to_owned(),
        write_id: hex::encode(id),
        digest: digest(written),
    }
}

/// True when the path is gone, also because a directory on the way to it was
/// replaced by a file.
fn is_missing(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

fn exists(path: &Path) -> io::Result<bool> {
    match path.try_exists() {
        Err(e) if is_missing(&e) => Ok(false),
        found => found,
    }
}

/// Reads a file, `None` when there is none. Refuses a symlink, and anything
/// else that is not a regular file: reading a FIFO would block.
fn read_regular(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(invalid(format!("{} is a symlink", path.display())))
        }
        Ok(meta) if !meta.is_file() => {
            Err(invalid(format!("{} is not a regular file", path.display())))
        }
        Ok(_) => std::fs::read(path).map(Some),
        Err(e) if is_missing(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// `https://top.example` as the `originAttributes` Firefox keys a partitioned
/// cookie by (`^partitionKey=%28https%2Ctop.example%29`).
fn origin_attributes(partition: Option<&str>) -> String {
    let Some(p) = partition.filter(|p| !p.is_empty()) else {
        return String::new();
    };
    match p.split_once("://") {
        Some((scheme, host)) => format!("^partitionKey=%28{scheme}%2C{host}%29"),
        None => String::new(),
    }
}

/// The columns of `moz_cookies` an import fills, in the order of its rows.
const COOKIE_COLUMNS: [&str; 13] = [
    "originAttributes",
    "name",
    "value",
    "host",
    "path",
    "expiry",
    "lastAccessed",
    "creationTime",
    "isSecure",
    "isHttpOnly",
    "sameSite",
    "schemeMap",
    "isPartitionedAttributeSet",
];

/// Creates `moz_cookies` when there is none. Returns the database's schema
/// version. That of a table Firefox made stays: Firefox migrates the rows by
/// it, and with a wrong one takes every expiry the user has in the wrong unit.
fn cookies_schema(conn: &rusqlite::Connection) -> rusqlite::Result<i64> {
    if conn.table_exists(None, "moz_cookies")? {
        return conn.query_row("PRAGMA user_version", [], |r| r.get(0));
    }
    conn.execute_batch(&format!(
        "PRAGMA user_version = {COOKIES_SCHEMA_VERSION};
         CREATE TABLE moz_cookies (id INTEGER PRIMARY KEY, originAttributes TEXT NOT NULL DEFAULT '',
          name TEXT, value TEXT, host TEXT, path TEXT, expiry INTEGER, lastAccessed INTEGER,
          creationTime INTEGER, isSecure INTEGER, isHttpOnly INTEGER, inBrowserElement INTEGER DEFAULT 0,
          sameSite INTEGER DEFAULT 0, schemeMap INTEGER DEFAULT 0, isPartitionedAttributeSet INTEGER DEFAULT 0,
          CONSTRAINT moz_uniqueid UNIQUE (name, host, path, originAttributes));"
    ))?;
    Ok(COOKIES_SCHEMA_VERSION)
}

/// Cookies into `profile/cookies.sqlite` (created at schema 16 when missing).
pub fn install_cookies(
    profile: &Path,
    items: &[CookieItem],
    record: &mut ImportRecord,
) -> Result<usize> {
    if items.is_empty() {
        return Ok(0);
    }
    let db = profile.join("cookies.sqlite");
    record.guard(&db)?;
    record.create_dir_all(profile)?;
    if !db.try_exists()? {
        record.file_created(&db)?;
        ensure_private_db(&db)?;
    }
    let mut conn = rusqlite::Connection::open(&db)
        .map_err(|e| perr(format!("opening cookies.sqlite: {e}")))?;
    // All rows or none: a failure must not leave cookies that nothing names.
    let conn = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| perr(format!("opening cookies.sqlite: {e}")))?;
    let version = cookies_schema(&conn).map_err(|e| perr(format!("creating moz_cookies: {e}")))?;
    let now_us = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0);
    // An older Firefox has not all of them.
    let present: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info('moz_cookies')")
        .and_then(|mut names| names.query_map([], |r| r.get(0))?.collect())
        .map_err(perr)?;
    let is_present = |column: &str| present.iter().any(|c| c == column);
    let columns: Vec<&str> = COOKIE_COLUMNS
        .iter()
        .copied()
        .filter(|c| is_present(c))
        .collect();
    let mut merger = Merger::new(
        &conn,
        "moz_cookies",
        columns,
        &CookieRowRef::FIREFOX_COLUMNS,
    )
    .map_err(perr)?;
    let mut rows = Vec::with_capacity(items.len());
    for c in items {
        let attrs = origin_attributes(c.extra.partition_key.as_deref());
        let micros = |chrome: Option<i64>| {
            chrome
                .filter(|v| *v > CHROME_EPOCH_OFFSET_MICROS)
                .map(|v| v - CHROME_EPOCH_OFFSET_MICROS)
                .unwrap_or(now_us)
        };
        // Chromium's microseconds since 1601 to Firefox's milliseconds (before
        // schema 16, seconds) since 1970; a session cookie (0) stays 0 and
        // Firefox treats it as one.
        let unit = if version < MILLISECONDS_SCHEMA_VERSION {
            1_000_000
        } else {
            1000
        };
        let expiry = c
            .expires_utc
            .saturating_sub(CHROME_EPOCH_OFFSET_MICROS)
            .max(0)
            / unit;
        let partitioned = !attrs.is_empty();
        let row: [(&str, rusqlite::types::Value); 13] = [
            ("originAttributes", attrs.into()),
            ("name", c.name.clone().into()),
            // Firefox reads the column as text either way, byte for byte.
            (
                "value",
                match String::from_utf8(c.value.clone()) {
                    Ok(text) => text.into(),
                    Err(e) => e.into_bytes().into(),
                },
            ),
            ("host", c.host_key.clone().into()),
            ("path", c.path.clone().into()),
            ("expiry", expiry.into()),
            ("lastAccessed", micros(c.extra.last_access_utc).into()),
            ("creationTime", micros(c.extra.creation_utc).into()),
            ("isSecure", (c.is_secure as i64).into()),
            ("isHttpOnly", (c.is_httponly as i64).into()),
            ("sameSite", c.samesite.clamp(0, 2).into()),
            ("schemeMap", if c.is_secure { 2i64 } else { 1 }.into()),
            ("isPartitionedAttributeSet", (partitioned as i64).into()),
        ];
        let row = row.into_iter().filter(|(c, _)| is_present(c));
        let merged = merger
            .merge(row.map(|(_, value)| value).collect())
            .map_err(|e| perr(format!("writing a cookie: {e}")))?;
        let Some(merged) = merged else { continue };
        rows.push(ItemRef::Cookie(CookieRowRef {
            db: db.clone(),
            host_key: c.host_key.clone(),
            name: c.name.clone(),
            path: c.path.clone(),
            key: merged.key,
            prior: merged.prior,
        }));
    }
    drop(merger);
    record.merging(rows)?;
    conn.commit()
        .map_err(|e| perr(format!("saving the cookies: {e}")))?;
    Ok(items.len())
}

/// `https://a.example:8443` as Firefox's `storage/default` directory name:
/// always one plain path component. Only a `file:` origin has a path, whose
/// separators Firefox writes as `+`; anywhere else one is refused.
fn origin_dir(origin: &str) -> Result<String> {
    const RESERVED: [char; 9] = ['/', '\\', ':', '*', '?', '"', '<', '>', '|'];
    let refuse = || perr(format!("not a usable localStorage origin: {origin:?}"));
    let name = match origin.split_once("://") {
        Some(("file", path)) => {
            if path.split(['/', '\\']).any(|s| s == "." || s == "..") {
                return Err(refuse());
            }
            format!("file+++{}", path.replace(RESERVED, "+"))
        }
        Some((_, host)) if host.contains("..") => return Err(refuse()),
        Some((scheme, host)) => format!("{scheme}+++{}", host.replace(':', "+")),
        None => origin.to_string(),
    };
    if name.contains(|c: char| c.is_control() || RESERVED.contains(&c))
        || matches!(name.as_str(), "" | "." | "..")
    {
        return Err(refuse());
    }
    Ok(name)
}

/// One row of `data`, as kept in the undo log.
#[derive(PartialEq, Serialize, Deserialize)]
struct StorageRow {
    utf16_length: i64,
    conversion_type: i64,
    compression_type: i64,
    last_access_time: i64,
    /// Hex.
    value: String,
}

impl StorageRow {
    fn read(conn: &rusqlite::Connection, key: &str) -> rusqlite::Result<Option<Self>> {
        use rusqlite::OptionalExtension;
        conn.query_row(
            "SELECT utf16_length, conversion_type, compression_type, last_access_time, value
             FROM data WHERE key = ?1",
            [key],
            |r| {
                Ok(Self {
                    utf16_length: r.get(0)?,
                    conversion_type: r.get(1)?,
                    compression_type: r.get(2)?,
                    last_access_time: r.get(3)?,
                    value: hex::encode(r.get_ref(4)?.as_bytes()?),
                })
            },
        )
        .optional()
    }

    /// The row that holds `item`'s value: UTF-8, or the UTF-16 Firefox keeps
    /// when the value is not valid text.
    fn of(item: &LocalStorageItem) -> Self {
        let exact = item.exact_utf16le();
        Self {
            utf16_length: match &exact {
                Some(units) => units.len() / 2,
                None => item.value.encode_utf16().count(),
            } as i64,
            conversion_type: exact.is_none() as i64,
            compression_type: 0,
            last_access_time: 0,
            value: hex::encode(exact.as_deref().unwrap_or(item.value.as_bytes())),
        }
    }

    /// The stored value.
    fn bytes(&self) -> io::Result<Vec<u8>> {
        hex::decode(&self.value).map_err(|e| invalid(e.to_string()))
    }

    /// Makes this the row at `key`.
    fn write(&self, conn: &rusqlite::Connection, key: &str) -> io::Result<()> {
        let value = self.bytes()?;
        conn.execute(
            "INSERT OR REPLACE INTO data
             (key, utf16_length, conversion_type, compression_type, last_access_time, value)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                key,
                self.utf16_length,
                self.conversion_type,
                self.compression_type,
                self.last_access_time,
                value
            ],
        )
        .map_err(io::Error::other)?;
        Ok(())
    }
}

/// What replacing `old` by `new` at `key` adds to the database's `usage`.
fn usage_change(key: &str, old: Option<&StorageRow>, new: Option<&StorageRow>) -> i64 {
    let size = |r: Option<&StorageRow>| r.map_or(0, |r| (key.len() + r.value.len() / 2) as i64);
    size(new) - size(old)
}

fn add_usage(conn: &rusqlite::Connection, change: i64) -> rusqlite::Result<usize> {
    conn.execute("UPDATE database SET usage = MAX(0, usage + ?1)", [change])
}

/// localStorage into `profile/storage/default/<origin>/ls/data.sqlite`. Values
/// are written uncompressed, a form Firefox reads as it does its own.
/// An unusable origin fails the import before anything is written.
pub fn install_local_storage(
    profile: &Path,
    items: &[LocalStorageItem],
    record: &mut ImportRecord,
) -> Result<usize> {
    let mut by_origin: BTreeMap<&str, (PathBuf, Vec<&LocalStorageItem>)> = BTreeMap::new();
    for i in items {
        let store = Path::new("storage/default")
            .join(origin_dir(&i.origin)?)
            .join("ls/data.sqlite");
        by_origin
            .entry(i.origin.as_str())
            .or_insert_with(|| (store, Vec::new()))
            .1
            .push(i);
    }
    let _writes = profile_writes();
    let mut n = 0;
    for (origin, (store, rows)) in by_origin {
        probe(profile, &store).map_err(perr)?;
        let db = profile.join(&store);
        let existed = db.try_exists()?;
        if let Some(dir) = db.parent() {
            record.create_dir_all(dir)?;
        }
        let rows: Vec<(&str, StorageRow)> = rows
            .into_iter()
            .map(|item| (item.key.as_str(), StorageRow::of(item)))
            .collect();
        let writes = rows
            .iter()
            .map(|(key, row)| Ok(item_ref(profile, &store, key, &row.bytes()?)))
            .collect::<io::Result<Vec<FirefoxItemRef>>>()?;
        let mut log = UndoLog::load(profile)?;
        log.store(&store).created |= !existed;
        let mut logged = false;
        let mut merge = || -> Result<()> {
            if !existed {
                ensure_private_db(&db)?;
            }
            let mut conn = rusqlite::Connection::open(&db)
                .map_err(|e| perr(format!("opening data.sqlite: {e}")))?;
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(perr)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS database (origin TEXT NOT NULL, usage INTEGER NOT NULL DEFAULT 0,
                  last_vacuum_time INTEGER NOT NULL DEFAULT 0, last_analyze_time INTEGER NOT NULL DEFAULT 0,
                  last_vacuum_size INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE IF NOT EXISTS data (key TEXT PRIMARY KEY, utf16_length INTEGER NOT NULL,
                  conversion_type INTEGER NOT NULL, compression_type INTEGER NOT NULL,
                  last_access_time INTEGER NOT NULL DEFAULT 0, value BLOB NOT NULL);",
            )
            .map_err(perr)?;
            if !existed {
                tx.execute("INSERT INTO database (origin) VALUES (?1)", [origin])
                    .map_err(perr)?;
            }
            let mut usage = 0;
            for ((key, new), write) in rows.iter().zip(&writes) {
                let prior = StorageRow::read(&tx, key).map_err(perr)?;
                new.write(&tx, key)?;
                usage += usage_change(key, prior.as_ref(), Some(new));
                let prior = prior.map(serde_json::to_value).transpose().map_err(perr)?;
                log.store(&store).push(write, prior);
            }
            add_usage(&tx, usage).map_err(perr)?;
            // Ledgered only once the undo log knows what each write replaces:
            // undoing an item the log does not know deletes any equal value,
            // which here could be the user's own.
            log.save(profile)?;
            logged = true;
            record.merging(writes.iter().cloned().map(ItemRef::Firefox).collect())?;
            tx.commit().map_err(perr)
        };
        let merged = merge();
        if merged.is_err() && !existed && !logged {
            // Nothing names the new file, so no wipe would remove it.
            let _ = std::fs::remove_file(&db);
        }
        merged?;
        n += rows.len();
    }
    Ok(n)
}

fn uuid(rng: &mut impl rand::RngCore) -> String {
    let mut b = [0u8; 16];
    rng.fill_bytes(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex::encode(b);
    format!(
        "{{{}-{}-{}-{}-{}}}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}

/// Saved logins into `profile/logins.json`, encrypted under the profile's own
/// `key4.db` 3DES key (empty master password). A profile with no `key4.db`
/// yet, or with no 3DES key in it, gets a notice and the logins wait; one with
/// a master password fails the import. Nothing is guessed. A login the profile
/// already has for the same site and username is updated in place; a
/// `logins.json` that cannot be read fails the import and stays as it is.
pub fn install_logins(
    profile: &Path,
    items: &[LoginItem],
    record: &mut ImportRecord,
) -> Result<usize> {
    if items.is_empty() {
        return Ok(0);
    }
    let Some(keys) = login_keys(profile)? else {
        record.notices.push(
            "Saved passwords were not sent: Firefox here has no password key yet. Open it once in \
             this Space, then send the passwords again."
                .into(),
        );
        return Ok(0);
    };
    // Firefox still opens 3DES logins after it has added an AES key. Any other
    // key cut down to 24 bytes would seal a login Firefox can never open.
    let Some(seal) = keys.iter().find(|k| k.key.len() == TDES_KEY_LEN) else {
        record.notices.push(
            "Saved passwords were not sent: Firefox here only has a newer kind of password key, \
             which cannot be written to yet."
                .into(),
        );
        return Ok(0);
    };
    let _writes = profile_writes();
    let store = Path::new(LOGINS);
    let path = profile.join(store);
    let found = read_logins(&path)?;
    let existed = found.is_some();
    let mut doc =
        found.unwrap_or_else(|| serde_json::json!({"nextId": 1, "logins": [], "version": 3}));
    let mut next = doc["nextId"].as_i64().unwrap_or_else(|| {
        let ids = logins_of(&doc).iter().filter_map(|e| e["id"].as_i64());
        ids.max().unwrap_or(0) + 1
    });
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    // The OS RNG (IVs, GUIDs): never a userspace PRNG a memory snapshot
    // would share with every clone.
    let mut rng = rand::rngs::OsRng;
    let mut log = UndoLog::load(profile)?;
    if !existed {
        log.store(store).created = true;
    }
    let mut writes = Vec::with_capacity(items.len());
    for l in items {
        let mut iv = [0u8; 8];
        rand::RngCore::fill_bytes(&mut rng, &mut iv);
        let user = firefox_nss::encrypt_sdr(&seal.key, &seal.id, &iv, l.username.as_bytes())
            .map_err(perr)?;
        rand::RngCore::fill_bytes(&mut rng, &mut iv);
        let pass = firefox_nss::encrypt_sdr(&seal.key, &seal.id, &iv, &l.password).map_err(perr)?;
        let logins = logins_mut(&mut doc)?;
        let same = logins.iter_mut().find_map(|e| {
            let guid = e["guid"].as_str()?.to_owned();
            is_login_for(e, l, &keys).then_some((guid, e))
        });
        let (guid, prior) = match same {
            Some((guid, e)) => {
                let prior = e.clone();
                e["encryptedUsername"] = user.into();
                e["encryptedPassword"] = pass.as_str().into();
                e["encType"] = 1.into();
                e["timePasswordChanged"] = now_ms.into();
                (guid, Some(prior))
            }
            None => {
                let guid = uuid(&mut rng);
                logins.push(serde_json::json!({
                    "id": next, "hostname": l.origin, "httpRealm": null, "formSubmitURL": l.origin,
                    "usernameField": "", "passwordField": "",
                    "encryptedUsername": user, "encryptedPassword": pass,
                    "guid": guid, "encType": 1,
                    "timeCreated": now_ms, "timeLastUsed": now_ms, "timePasswordChanged": now_ms, "timesUsed": 1
                }));
                next += 1;
                (guid, None)
            }
        };
        let write = item_ref(profile, store, &guid, pass.as_bytes());
        log.store(store).push(&write, prior);
        writes.push(write);
    }
    doc["nextId"] = next.into();
    // The undo log first: a login is never in the profile, or ledgered,
    // without it.
    log.save(profile)?;
    record.merging(writes.into_iter().map(ItemRef::Firefox).collect())?;
    write_private_atomic(&path, &serde_json::to_vec(&doc).map_err(perr)?)?;
    Ok(items.len())
}

/// True when `entry` is the web-form login for the same site and username.
fn is_login_for(entry: &Value, item: &LoginItem, keys: &[LoginKey]) -> bool {
    entry["hostname"] == item.origin.as_str()
        && entry["httpRealm"].is_null()
        && entry["encryptedUsername"].as_str().is_some_and(|user| {
            firefox_nss::decrypt_sdr_with(keys, user)
                .is_ok_and(|user| user.as_slice() == item.username.as_bytes())
        })
}

/// A `logins.json` document, `None` when there is no file. Anything without a
/// list of logins is an error.
fn read_logins(path: &Path) -> io::Result<Option<Value>> {
    let Some(bytes) = read_regular(path)? else {
        return Ok(None);
    };
    let bad = |why: &str| invalid(format!("{} is not valid: {why}", path.display()));
    let doc: Value = serde_json::from_slice(&bytes).map_err(|e| bad(&e.to_string()))?;
    if !doc["logins"].is_array() {
        return Err(bad("it has no list of logins"));
    }
    Ok(Some(doc))
}

fn logins_of(doc: &Value) -> &[Value] {
    doc["logins"].as_array().map_or(&[], Vec::as_slice)
}

fn logins_mut(doc: &mut Value) -> io::Result<&mut Vec<Value>> {
    doc["logins"]
        .as_array_mut()
        .ok_or_else(|| invalid("no list of logins".into()))
}

fn login_at(doc: &Value, guid: &str) -> Option<usize> {
    logins_of(doc)
        .iter()
        .position(|e| e["guid"].as_str() == Some(guid))
}

/// Puts `entry` (or nothing) where the login at `at` is.
fn set_login(doc: &mut Value, at: usize, entry: Option<Value>) -> io::Result<()> {
    let logins = logins_mut(doc)?;
    match entry {
        Some(entry) => logins[at] = entry,
        None => {
            logins.remove(at);
        }
    }
    Ok(())
}

/// What [`undo_items`] did.
pub(crate) struct Undone {
    /// Items deleted or put back.
    pub items: u32,
    /// The store was created by an import and is empty again: deleted.
    pub store_removed: bool,
}

/// What an item should become.
enum Goal {
    /// The value from before the import; `None` deletes the item.
    Restore(Option<Value>),
    /// The undo log does not know the write: delete the item, but only if it
    /// still is exactly what the import wrote (this digest).
    DeleteIfUnchanged(String),
}

impl Goal {
    /// The item's new value (`Some(None)` deletes it), or `None` to leave it
    /// as it is.
    fn resolve(&self, current: &[u8]) -> Option<Option<&Value>> {
        match self {
            Self::Restore(prior) => Some(prior.as_ref()),
            Self::DeleteIfUnchanged(written) => (*written == digest(current)).then_some(None),
        }
    }
}

/// Takes the writes `items` name back out of one store of `profile`. An item
/// that is gone by now stays gone. On an error the undo log is unchanged and
/// the call can be repeated.
pub(crate) fn undo_items(
    profile: &Path,
    store: &Path,
    kind: StoreKind,
    items: &[&FirefoxItemRef],
) -> io::Result<Undone> {
    let _writes = profile_writes();
    let mut log = UndoLog::load(profile)?;
    let mut undo = log.stores.remove(&store_name(store)).unwrap_or_default();
    let mut goals: BTreeMap<&str, Goal> = BTreeMap::new();
    for item in items {
        let mut none = Vec::new();
        let writes = undo.items.get_mut(&item.key).unwrap_or(&mut none);
        match writes.iter().position(|w| w.id == item.write_id) {
            Some(at) => {
                let taken = writes.remove(at);
                match writes.get_mut(at) {
                    Some(above) => above.prior = taken.prior,
                    None => {
                        goals.insert(&item.key, Goal::Restore(taken.prior));
                    }
                }
            }
            None if writes.is_empty() => {
                goals
                    .entry(&item.key)
                    .or_insert_with(|| Goal::DeleteIfUnchanged(item.digest.clone()));
            }
            // Another delivery wrote the current value.
            None => {}
        }
    }
    undo.items.retain(|_, writes| !writes.is_empty());

    let path = profile.join(store);
    let changed = match kind {
        StoreKind::Logins => {
            let guids: Vec<&str> = items.iter().map(|i| i.key.as_str()).collect();
            undo_logins(profile, &goals, &guids)?
        }
        StoreKind::LocalStorage => undo_local_storage(&path, &goals)?,
    };
    let mut store_removed = false;
    if !undo.items.is_empty() {
        log.stores.insert(store_name(store), undo);
    } else if undo.created && exists(&path)? {
        let empty = match kind {
            // Firefox would bring a missing file back from its backup.
            StoreKind::Logins => {
                read_logins(&path)?.is_some_and(|d| logins_of(&d).is_empty())
                    && !profile.join(LOGINS_BACKUP).try_exists()?
            }
            StoreKind::LocalStorage => local_storage_is_empty(&path)?,
        };
        if empty {
            std::fs::remove_file(&path)?;
            store_removed = true;
        }
    }
    log.save(profile)?;
    Ok(Undone {
        items: changed,
        store_removed,
    })
}

/// Applies `goals` to `logins.json`, then brings the logins `guids` in
/// Firefox's backup copy in line with it.
fn undo_logins(profile: &Path, goals: &BTreeMap<&str, Goal>, guids: &[&str]) -> io::Result<u32> {
    let path = profile.join(LOGINS);
    let backup_path = profile.join(LOGINS_BACKUP);
    // Both are read before either is written: an unreadable backup must not
    // leave a half-done undo.
    let mut main = read_logins(&path)?;
    let backup = read_logins(&backup_path)?;
    let mut changed = 0;
    if let Some(doc) = &mut main {
        for (guid, goal) in goals {
            let Some(at) = login_at(doc, guid) else {
                continue;
            };
            let current = logins_of(doc)[at]["encryptedPassword"]
                .as_str()
                .unwrap_or_default();
            if let Some(entry) = goal.resolve(current.as_bytes()) {
                set_login(doc, at, entry.cloned())?;
                changed += 1;
            }
        }
        if changed > 0 {
            write_logins(&path, doc)?;
        }
    }

    let Some(mut backup) = backup else {
        return Ok(changed);
    };
    let before = backup.clone();
    for guid in guids {
        let Some(at) = login_at(&backup, guid) else {
            continue;
        };
        let entry = match (&main, goals.get(guid)) {
            (Some(doc), _) => login_at(doc, guid).map(|at| logins_of(doc)[at].clone()),
            (None, Some(goal)) => {
                let current = logins_of(&backup)[at]["encryptedPassword"]
                    .as_str()
                    .unwrap_or_default();
                match goal.resolve(current.as_bytes()) {
                    Some(entry) => entry.cloned(),
                    None => continue,
                }
            }
            (None, None) => continue,
        };
        set_login(&mut backup, at, entry)?;
    }
    if backup != before {
        write_logins(&backup_path, &backup)?;
    }
    Ok(changed)
}

/// Writes a login document and checks that it reads back the same.
fn write_logins(path: &Path, doc: &Value) -> io::Result<()> {
    write_private_atomic(path, &serde_json::to_vec(doc)?)?;
    if read_logins(path)?.as_ref() != Some(doc) {
        return Err(io::Error::other("the logins did not read back as written"));
    }
    Ok(())
}

/// Opens an existing database; never creates one.
fn open_storage(path: &Path) -> rusqlite::Result<rusqlite::Connection> {
    rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
}

fn has_storage_table(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'data'",
        [],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n > 0)
}

fn local_storage_is_empty(path: &Path) -> io::Result<bool> {
    let count = || -> rusqlite::Result<i64> {
        let conn = open_storage(path)?;
        if !has_storage_table(&conn)? {
            return Ok(0);
        }
        conn.query_row("SELECT count(*) FROM data", [], |r| r.get(0))
    };
    count().map(|n| n == 0).map_err(io::Error::other)
}

fn undo_local_storage(path: &Path, goals: &BTreeMap<&str, Goal>) -> io::Result<u32> {
    if goals.is_empty() || !exists(path)? {
        return Ok(0);
    }
    let sql = io::Error::other::<rusqlite::Error>;
    let mut conn = open_storage(path).map_err(sql)?;
    // Deleted values are overwritten, not left in the file's free pages.
    conn.query_row("PRAGMA secure_delete = ON", [], |_| Ok(()))
        .map_err(sql)?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(sql)?;
    if !has_storage_table(&tx).map_err(sql)? {
        return Ok(0);
    }
    let mut usage = 0;
    let mut expected: Vec<(&str, Option<StorageRow>)> = Vec::new();
    for (key, goal) in goals {
        let Some(current) = StorageRow::read(&tx, key).map_err(sql)? else {
            continue;
        };
        let Some(prior) = goal.resolve(&current.bytes()?) else {
            continue;
        };
        let prior = prior.map(StorageRow::deserialize).transpose()?;
        match &prior {
            Some(row) => row.write(&tx, key)?,
            None => {
                tx.execute("DELETE FROM data WHERE key = ?1", [key])
                    .map_err(sql)?;
            }
        }
        usage += usage_change(key, Some(&current), prior.as_ref());
        expected.push((key, prior));
    }
    add_usage(&tx, usage).map_err(sql)?;
    tx.commit().map_err(sql)?;
    for (key, row) in &expected {
        if StorageRow::read(&conn, key).map_err(sql)? != *row {
            return Err(io::Error::other(
                "a localStorage value did not read back as written",
            ));
        }
    }
    Ok(expected.len() as u32)
}

fn open_key4(profile: &Path) -> Option<rusqlite::Connection> {
    let p = profile.join("key4.db");
    p.is_file().then(|| {
        rusqlite::Connection::open_with_flags(p, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()
    })?
}

/// Every key in the profile's `key4.db` (empty master password), `None` when it
/// has no `key4.db`. Firefox adds an AES key beside the 3DES one, under the same
/// key id, and keeps the private keys of certificates in the same table.
fn login_keys(profile: &Path) -> Result<Option<Vec<LoginKey>>> {
    let Some(conn) = open_key4(profile) else {
        return Ok(None);
    };
    let (salt, item2): (Vec<u8>, Vec<u8>) = conn
        .query_row(
            "SELECT item1, item2 FROM metaData WHERE id = 'password'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|e| perr(format!("Firefox key4.db has no password entry: {e}")))?;
    let mut st = conn
        .prepare("SELECT a102, a11 FROM nssPrivate WHERE a11 IS NOT NULL")
        .map_err(perr)?;
    let rows = st
        .query_map([], |r| {
            let id = r.get::<_, Option<Vec<u8>>>(0)?;
            Ok((id.unwrap_or_else(|| vec![0xf8; 16]), r.get(1)?))
        })
        .map_err(perr)?;
    let mut keys = Vec::new();
    let mut failed = None;
    for row in rows {
        let (id, a11): (Vec<u8>, Vec<u8>) = row.map_err(perr)?;
        match firefox_nss::master_key(&salt, &item2, &a11, b"") {
            Ok(key) => keys.push(LoginKey { id, key }),
            // One damaged key leaves the others usable; a master password
            // fails for all of them.
            Err(e) => failed = Some(e),
        }
    }
    if keys.is_empty() {
        return Err(failed.map_or_else(|| perr("Firefox key4.db has no login key"), perr));
    }
    Ok(Some(keys))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{block_private_write, LedgerStore, WipeReport};
    use cua_teleport_bundle::cookies::CookieExtra;
    use cua_teleport_bundle::firefox_nss::testing as nss;

    const MASTER: [u8; 24] = *b"0123456789abcdef01234567";

    fn cookie(host: &str, name: &str, value: &str, partition: Option<&str>) -> CookieItem {
        CookieItem {
            host_key: host.into(),
            name: name.into(),
            value: value.as_bytes().to_vec(),
            path: "/".into(),
            expires_utc: 1_900_000_000_000 * 1000 + CHROME_EPOCH_OFFSET_MICROS,
            is_secure: true,
            is_httponly: true,
            samesite: 1,
            extra: CookieExtra {
                creation_utc: Some(1_690_000_000_000_000 + CHROME_EPOCH_OFFSET_MICROS),
                partition_key: partition.map(str::to_string),
                ..Default::default()
            },
        }
    }

    /// A `key4.db` with no master password, as a Firefox that ran once has.
    fn key4(profile: &Path) {
        let (salt, item2, a11) = nss::key4_blobs(&MASTER, b"", true);
        let conn = rusqlite::Connection::open(profile.join("key4.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE metaData (id PRIMARY KEY, item1, item2); CREATE TABLE nssPrivate (id INTEGER PRIMARY KEY, a11, a102);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO metaData VALUES ('password', ?1, ?2)",
            rusqlite::params![salt, item2],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO nssPrivate (a11, a102) VALUES (?1, ?2)",
            rusqlite::params![a11, vec![0xf8u8; 16]],
        )
        .unwrap();
    }

    const AES: [u8; 32] = [7; 32];

    /// Another key in the `key4.db` of [`key4`], whose own row is 1.
    fn add_key(profile: &Path, row: i64, key: &[u8], id: &[u8]) {
        let (_, _, a11) = nss::key4_blobs(key, b"", true);
        rusqlite::Connection::open(profile.join("key4.db"))
            .unwrap()
            .execute(
                "INSERT INTO nssPrivate (id, a11, a102) VALUES (?1, ?2, ?3)",
                rusqlite::params![row, a11, id],
            )
            .unwrap();
    }

    #[test]
    fn cookies_land_in_moz_cookies_with_units_and_partition_and_wipe_by_row() {
        let home = tempfile::tempdir().unwrap();
        let profile = home.path().join("Profiles/cua.default-release");
        let mut record = ImportRecord::default();
        let n = install_cookies(
            &profile,
            &[
                cookie(".github.com", "user_session", "abc", None),
                cookie("example.com", "sid", "p", Some("https://top.example")),
            ],
            &mut record,
        )
        .unwrap();
        assert_eq!(n, 2);
        let conn = rusqlite::Connection::open(profile.join("cookies.sqlite")).unwrap();
        let (expiry, attrs, partitioned, created): (i64, String, i64, i64) = conn
            .query_row(
                "SELECT expiry, originAttributes, isPartitionedAttributeSet, creationTime FROM moz_cookies WHERE name = 'sid'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(expiry, 1_900_000_000_000, "milliseconds since 1970");
        assert_eq!(attrs, "^partitionKey=%28https%2Ctop.example%29");
        assert_eq!(partitioned, 1);
        assert_eq!(created, 1_690_000_000_000_000, "microseconds since 1970");
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 16);
        // Windows cannot delete a file a live connection still holds open.
        drop(conn);
        // Wipe deletes exactly those rows (the file was ours, so it goes too).
        let ledger = crate::ledger::Ledger::new("i", "firefox", &record, 0, 1);
        let report = crate::ledger::wipe(&ledger, home.path(), &crate::host::FakeHost::new());
        assert!(report.complete(), "{:?}", report.errors);
        assert!(!profile.join("cookies.sqlite").exists());
    }

    #[test]
    fn local_storage_lands_in_the_origins_ls_database() {
        let home = tempfile::tempdir().unwrap();
        let profile = home.path().join("p");
        let mut record = ImportRecord::default();
        let items = [LocalStorageItem {
            origin: "https://app.example:8443".into(),
            key: "token".into(),
            value: "caf\u{e9}".into(),
            key_raw: None,
            value_raw: None,
        }];
        assert_eq!(
            install_local_storage(&profile, &items, &mut record).unwrap(),
            1
        );
        let db = profile.join("storage/default/https+++app.example+8443/ls/data.sqlite");
        let conn = rusqlite::Connection::open(&db).unwrap();
        let (v, conv): (Vec<u8>, i64) = conn
            .query_row(
                "SELECT value, conversion_type FROM data WHERE key = 'token'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((v.as_slice(), conv), ("caf\u{e9}".as_bytes(), 1));
        let origin: String = conn
            .query_row("SELECT origin FROM database", [], |r| r.get(0))
            .unwrap();
        assert_eq!(origin, "https://app.example:8443");
        assert!(
            record.files.is_empty(),
            "the value is ledgered, not the file"
        );
        assert_eq!(record.firefox_items.len(), 1);
    }

    #[test]
    fn a_cookie_value_that_is_not_utf8_is_written_byte_for_byte() {
        let profile = tempfile::tempdir().unwrap();
        let mut item = cookie("a.test", "sid", "", None);
        item.value = b"caf\xe9".to_vec();
        install_cookies(profile.path(), &[item], &mut ImportRecord::default()).unwrap();
        let conn = rusqlite::Connection::open(profile.path().join("cookies.sqlite")).unwrap();
        // As Firefox asks for it: the bytes of the column's text.
        let hex: String = conn
            .query_row("SELECT hex(value) FROM moz_cookies", [], |r| r.get(0))
            .unwrap();
        assert_eq!(hex, "636166E9");
    }

    /// A value that is not valid text arrives as its exact UTF-16, the form
    /// Firefox itself stores it in, and a wipe still knows it as its own.
    #[test]
    fn a_value_with_a_lone_surrogate_is_written_exactly_and_wiped() {
        let home = tempfile::tempdir().unwrap();
        let profile = home.path().join("p");
        let mut record = ImportRecord::default();
        let item = LocalStorageItem {
            origin: "https://app.example".into(),
            key: "packed".into(),
            value: "A\u{fffd}".into(),
            key_raw: None,
            value_raw: Some("AEEAANg=".into()),
        };
        install_local_storage(&profile, &[item], &mut record).unwrap();
        let db = profile.join("storage/default/https+++app.example/ls/data.sqlite");
        let conn = rusqlite::Connection::open(&db).unwrap();
        let row = StorageRow::read(&conn, "packed").unwrap().unwrap();
        assert_eq!(row.value, "410000d8");
        assert_eq!((row.conversion_type, row.utf16_length), (0, 2));
        drop(conn);
        std::fs::remove_file(profile.join(UNDO_LOG)).unwrap();
        let ledger = crate::ledger::Ledger::new("i", "firefox", &record, 0, 1);
        let report = crate::ledger::wipe(&ledger, home.path(), &crate::host::FakeHost::new());
        assert!(report.complete(), "{:?}", report.errors);
        if db.exists() {
            let conn = rusqlite::Connection::open(&db).unwrap();
            assert!(StorageRow::read(&conn, "packed").unwrap().is_none());
        }
    }

    #[test]
    fn logins_are_encrypted_under_the_profiles_own_master_key_or_wait_with_a_notice() {
        let profile = tempfile::tempdir().unwrap();
        // No key4.db yet: a notice, nothing written.
        let mut record = ImportRecord::default();
        let login = LoginItem {
            origin: "https://github.com".into(),
            username: "octo".into(),
            password: b"gh-pw".to_vec(),
            signon_realm: "https://github.com/".into(),
        };
        assert_eq!(
            install_logins(profile.path(), std::slice::from_ref(&login), &mut record).unwrap(),
            0
        );
        assert!(record.notices[0].contains("Open it once"));
        assert!(!profile.path().join("logins.json").exists());
        // With its own key4.db the login is written and reads back.
        key4(profile.path());
        let mut record = ImportRecord::default();
        assert_eq!(
            install_logins(profile.path(), &[login], &mut record).unwrap(),
            1
        );
        let doc: serde_json::Value =
            serde_json::from_slice(&std::fs::read(profile.path().join("logins.json")).unwrap())
                .unwrap();
        let e = &doc["logins"][0];
        assert_eq!(e["hostname"], "https://github.com");
        let pw = cua_teleport_bundle::firefox_nss::decrypt_sdr(
            &MASTER,
            e["encryptedPassword"].as_str().unwrap(),
        )
        .unwrap();
        assert_eq!(&*pw, b"gh-pw");
        let user = cua_teleport_bundle::firefox_nss::decrypt_sdr(
            &MASTER,
            e["encryptedUsername"].as_str().unwrap(),
        )
        .unwrap();
        assert_eq!(&*user, b"octo");
        assert!(e["guid"].as_str().unwrap().starts_with('{'));
    }

    /// A home with a Firefox profile that ran once, and a ledger store.
    struct Space {
        home: tempfile::TempDir,
        ledgers: LedgerStore,
    }

    /// Key, conversion type, last access time and value of a `data` row.
    type Row = (String, i64, i64, Vec<u8>);

    impl Space {
        fn new() -> Self {
            let home = tempfile::tempdir().unwrap();
            let ledgers = LedgerStore::new(home.path().join("ledgers"));
            let space = Self { home, ledgers };
            std::fs::create_dir_all(space.profile()).unwrap();
            key4(&space.profile());
            space
        }

        fn profile(&self) -> PathBuf {
            self.home.path().join("profile")
        }

        /// Imports and ledgers a delivery, as the receiver does.
        fn deliver(&self, id: &str, logins: &[LoginItem], storage: &[LocalStorageItem]) {
            let mut record = ImportRecord::default();
            install_logins(&self.profile(), logins, &mut record).unwrap();
            install_local_storage(&self.profile(), storage, &mut record).unwrap();
            self.ledgers.commit(&record, id, "firefox", 0).unwrap();
        }

        fn wipe(&self, id: &str) -> WipeReport {
            self.ledgers
                .wipe_and_forget(id, self.home.path(), &crate::host::FakeHost::new())
                .unwrap()
                .expect("ledgered")
        }

        fn wipe_completely(&self, id: &str) -> WipeReport {
            let report = self.wipe(id);
            assert!(report.complete(), "{:?}", report.errors);
            assert!(report.refused.is_empty(), "{:?}", report.refused);
            assert!(self.ledgers.read(id).unwrap().is_none());
            report
        }

        fn doc(&self) -> Value {
            read_logins(&self.profile().join(LOGINS)).unwrap().unwrap()
        }

        /// (site, username, password) of every saved login.
        fn logins(&self) -> Vec<(String, String, String)> {
            let open = |v: &Value| {
                let plain =
                    cua_teleport_bundle::firefox_nss::decrypt_sdr(&MASTER, v.as_str().unwrap());
                String::from_utf8(plain.unwrap().to_vec()).unwrap()
            };
            logins_of(&self.doc())
                .iter()
                .map(|e| {
                    (
                        e["hostname"].as_str().unwrap().to_owned(),
                        open(&e["encryptedUsername"]),
                        open(&e["encryptedPassword"]),
                    )
                })
                .collect()
        }

        /// Saves a login the way the user's own Firefox does.
        fn user_saves(&self, guid: &str, site: &str, user: &str, password: &str) -> Value {
            let seal = |s: &str| nss::sealed_field(&MASTER, &[0xf8; 16], s.as_bytes());
            let entry = serde_json::json!({
                "id": 7, "hostname": site, "httpRealm": null, "formSubmitURL": "",
                "usernameField": "login", "passwordField": "pw",
                "encryptedUsername": seal(user), "encryptedPassword": seal(password),
                "guid": guid, "encType": 1, "timeCreated": 1, "timeLastUsed": 2,
                "timePasswordChanged": 3, "timesUsed": 4
            });
            let path = self.profile().join(LOGINS);
            let mut doc = read_logins(&path).unwrap().unwrap_or_else(
                || serde_json::json!({"nextId": 8, "logins": [], "version": 3, "disabledHosts": []}),
            );
            logins_mut(&mut doc).unwrap().push(entry.clone());
            std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
            entry
        }

        fn db(&self) -> PathBuf {
            self.profile()
                .join("storage/default/https+++app.example/ls/data.sqlite")
        }

        fn site_sets(&self, key: &str, value: &str) {
            let conn = rusqlite::Connection::open(self.db()).unwrap();
            // Not the form an import writes: UTF-16, with an access time.
            let utf16: Vec<u8> = value.encode_utf16().flat_map(u16::to_le_bytes).collect();
            conn.execute(
                "INSERT OR REPLACE INTO data VALUES (?1, ?2, 0, 0, 99, ?3)",
                rusqlite::params![key, value.len() as i64, utf16],
            )
            .unwrap();
        }

        /// Every row of the origin's database, and its usage.
        fn rows(&self) -> (Vec<Row>, i64) {
            let conn = rusqlite::Connection::open(self.db()).unwrap();
            let mut st = conn
                .prepare(
                    "SELECT key, conversion_type, last_access_time, value FROM data ORDER BY key",
                )
                .unwrap();
            let rows = st
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            let usage = conn
                .query_row("SELECT usage FROM database", [], |r| r.get(0))
                .unwrap();
            (rows, usage)
        }

        fn value(&self, key: &str) -> Option<String> {
            let conn = rusqlite::Connection::open(self.db()).unwrap();
            let row = StorageRow::read(&conn, key).unwrap()?;
            Some(String::from_utf8(hex::decode(row.value).unwrap()).unwrap())
        }

        /// An origin database the site made itself, holding `theme`.
        fn site_storage(&self) {
            std::fs::create_dir_all(self.db().parent().unwrap()).unwrap();
            let conn = rusqlite::Connection::open(self.db()).unwrap();
            conn.execute_batch(
                "CREATE TABLE database (origin TEXT NOT NULL, usage INTEGER NOT NULL DEFAULT 0,
                  last_vacuum_time INTEGER NOT NULL DEFAULT 0, last_analyze_time INTEGER NOT NULL DEFAULT 0,
                  last_vacuum_size INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE data (key TEXT PRIMARY KEY, utf16_length INTEGER NOT NULL,
                  conversion_type INTEGER NOT NULL, compression_type INTEGER NOT NULL,
                  last_access_time INTEGER NOT NULL DEFAULT 0, value BLOB NOT NULL);
                 INSERT INTO database (origin, usage) VALUES ('https://app.example', 500);",
            )
            .unwrap();
            drop(conn);
            self.site_sets("theme", "dark");
        }
    }

    fn login(site: &str, user: &str, password: &str) -> LoginItem {
        LoginItem {
            origin: site.into(),
            username: user.into(),
            password: password.as_bytes().to_vec(),
            signon_realm: format!("{site}/"),
        }
    }

    fn stored(key: &str, value: &str) -> LocalStorageItem {
        LocalStorageItem {
            origin: "https://app.example".into(),
            key: key.into(),
            value: value.into(),
            key_raw: None,
            value_raw: None,
        }
    }

    fn row(site: &str, user: &str, password: &str) -> (String, String, String) {
        (site.into(), user.into(), password.into())
    }

    /// Delivers to a profile that holds a login under each of its two keys: both
    /// are updated in place, a new one opens with the 3DES key, and a wipe puts
    /// the user's own back.
    fn deliver_to_a_profile_with_two_keys(s: &Space) {
        s.user_saves("{old}", "https://old.example", "ada", "own-old");
        s.user_saves("{new}", "https://new.example", "ada", "own-new");
        let mut doc = s.doc();
        for (field, plain) in [
            ("encryptedUsername", "ada"),
            ("encryptedPassword", "own-new"),
        ] {
            doc["logins"][1][field] =
                nss::sealed_field_aes(&AES, &[0xf8; 16], plain.as_bytes()).into();
        }
        std::fs::write(s.profile().join(LOGINS), doc.to_string()).unwrap();
        let sent = [
            login("https://old.example", "ada", "sent-old"),
            login("https://new.example", "ada", "sent-new"),
            login("https://added.example", "ada", "sent-added"),
        ];
        s.deliver("a", &sent, &[]);
        let guids: Vec<_> = logins_of(&s.doc())
            .iter()
            .map(|e| e["guid"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(guids.len(), 3, "a login was saved twice: {guids:?}");
        assert_eq!(guids[..2], ["{old}", "{new}"]);
        // Opened with the 3DES key alone, as Firefox opens a 3DES login.
        assert_eq!(
            s.logins(),
            [
                row("https://old.example", "ada", "sent-old"),
                row("https://new.example", "ada", "sent-new"),
                row("https://added.example", "ada", "sent-added"),
            ]
        );
        s.wipe_completely("a");
        assert_eq!(s.doc()["logins"], doc["logins"]);
    }

    #[test]
    fn logins_land_in_a_profile_whose_aes_key_comes_after_the_3des_one() {
        let s = Space::new();
        add_key(&s.profile(), 2, &AES, &[0xf8; 16]);
        deliver_to_a_profile_with_two_keys(&s);
    }

    #[test]
    fn logins_land_in_a_profile_whose_aes_key_comes_before_the_3des_one() {
        let s = Space::new();
        add_key(&s.profile(), 0, &AES, &[0xf8; 16]);
        deliver_to_a_profile_with_two_keys(&s);
    }

    /// The private key of a certificate the user added sits in the same table.
    #[test]
    fn logins_are_not_sealed_with_a_certificates_private_key() {
        let s = Space::new();
        add_key(&s.profile(), 0, &[3; 121], &[9; 20]);
        s.deliver("a", &[login("https://a.example", "ada", "pw")], &[]);
        assert_eq!(s.logins(), [row("https://a.example", "ada", "pw")]);
    }

    #[test]
    fn a_profile_with_only_an_aes_key_gets_a_notice_and_no_unreadable_login() {
        let s = Space::new();
        add_key(&s.profile(), 2, &AES, &[0xf8; 16]);
        rusqlite::Connection::open(s.profile().join("key4.db"))
            .unwrap()
            .execute("DELETE FROM nssPrivate WHERE id = 1", [])
            .unwrap();
        let mut record = ImportRecord::default();
        let sent = [login("https://a.example", "ada", "pw")];
        assert_eq!(install_logins(&s.profile(), &sent, &mut record).unwrap(), 0);
        assert!(record.notices[0].contains("newer kind of password key"));
        assert!(!s.profile().join(LOGINS).exists());
    }

    #[test]
    fn wiping_an_import_into_a_used_profile_leaves_the_users_data_as_it_was() {
        let s = Space::new();
        s.user_saves("{mine}", "https://mine.example", "me", "own");
        s.site_storage();
        let (doc, rows) = (s.doc(), s.rows());
        s.deliver(
            "a",
            &[login("https://github.com", "octo", "gh")],
            &[stored("token", "secret-token-value")],
        );
        assert_eq!(s.logins().len(), 2);
        assert_eq!(s.value("token").as_deref(), Some("secret-token-value"));

        let report = s.wipe_completely("a");
        assert_eq!(report.login_rows_removed, 1);
        assert_eq!(report.local_storage_keys_removed, 1);
        assert!(report.removed_paths.is_empty(), "both stores were there");
        assert_eq!(s.doc()["logins"], doc["logins"]);
        assert_eq!(s.doc()["disabledHosts"], doc["disabledHosts"]);
        assert_eq!(s.rows(), rows, "rows and usage");
        let file = std::fs::read(s.db()).unwrap();
        let secret = b"secret-token-value";
        assert!(!file.windows(secret.len()).any(|w| w == secret));
        assert!(!s.profile().join(UNDO_LOG).exists());
    }

    #[test]
    fn data_added_after_an_import_into_a_clean_profile_survives_the_wipe() {
        let s = Space::new();
        s.deliver(
            "a",
            &[login("https://github.com", "octo", "gh")],
            &[stored("token", "t")],
        );
        let mine = s.user_saves("{new}", "https://new.example", "me", "own");
        s.site_sets("theme", "dark");
        s.wipe_completely("a");
        assert_eq!(s.doc()["logins"], serde_json::json!([mine]));
        assert_eq!(s.value("token"), None);
        assert_eq!(s.rows().0.len(), 1, "the site's own value stays");
    }

    #[test]
    fn stores_an_import_created_go_once_nothing_is_left_in_them() {
        let s = Space::new();
        let logins = [login("https://github.com", "octo", "gh")];
        s.deliver("a", &logins, &[stored("token", "t")]);
        s.deliver("b", &[login("https://b.example", "b", "b")], &[]);
        s.wipe_completely("a");
        assert_eq!(s.logins(), [row("https://b.example", "b", "b")]);
        assert!(!s.profile().join("storage").exists());
        s.wipe_completely("b");
        assert!(!s.profile().join(LOGINS).exists());
        assert!(!s.profile().join(UNDO_LOG).exists());
    }

    #[test]
    fn a_replaced_login_or_value_comes_back_exactly() {
        let s = Space::new();
        s.user_saves("{mine}", "https://github.com", "octo", "old");
        s.user_saves("{other}", "https://github.com", "second", "other");
        s.site_storage();
        s.site_sets("token", "old");
        let (doc, rows) = (s.doc(), s.rows());
        s.deliver(
            "a",
            &[login("https://github.com", "octo", "new")],
            &[stored("token", "new")],
        );
        assert_eq!(
            s.logins(),
            [
                row("https://github.com", "octo", "new"),
                row("https://github.com", "second", "other")
            ],
            "updated in place, only for the same username"
        );
        assert_eq!(s.value("token").as_deref(), Some("new"));
        s.wipe_completely("a");
        assert_eq!(s.doc()["logins"], doc["logins"]);
        assert_eq!(s.rows(), rows);
    }

    /// Two deliveries that both replace the user's own login and token, and
    /// each add one of their own.
    fn overlapping() -> Space {
        let s = Space::new();
        s.user_saves("{mine}", "https://github.com", "octo", "old");
        s.site_storage();
        s.site_sets("token", "old");
        for id in ["a", "b"] {
            s.deliver(
                id,
                &[
                    login("https://github.com", "octo", id),
                    login(&format!("https://{id}.example"), id, id),
                ],
                &[stored("token", id), stored(id, id)],
            );
        }
        s
    }

    #[test]
    fn overlapping_deliveries_are_wiped_one_at_a_time_in_either_order() {
        let clean = Space::new();
        clean.site_storage();
        clean.site_sets("token", "old");

        for (first, second) in [("a", "b"), ("b", "a")] {
            let s = overlapping();
            s.wipe_completely(first);
            assert_eq!(
                s.logins(),
                [
                    row("https://github.com", "octo", second),
                    row(&format!("https://{second}.example"), second, second)
                ]
            );
            assert_eq!(s.value("token").as_deref(), Some(second));
            assert_eq!(s.value(first), None);
            assert_eq!(s.value(second).as_deref(), Some(second));
            // The wiped delivery's token is not kept as something to restore.
            let log = std::fs::read_to_string(s.profile().join(UNDO_LOG)).unwrap();
            assert!(!log.contains(&format!("\"value\":\"{}\"", hex::encode(first))));
            s.wipe_completely(second);
            assert_eq!(s.logins(), [row("https://github.com", "octo", "old")]);
            assert_eq!(s.rows(), clean.rows());
        }
    }

    #[test]
    fn a_delivery_repeated_under_one_id_is_wiped_whole() {
        let s = Space::new();
        s.site_storage();
        s.site_sets("token", "old");
        let rows = s.rows();
        s.deliver("a", &[], &[stored("token", "a1")]);
        s.deliver("b", &[], &[stored("token", "b")]);
        s.deliver("a", &[], &[stored("token", "a2")]);
        s.wipe_completely("a");
        assert_eq!(s.value("token").as_deref(), Some("b"));
        s.wipe_completely("b");
        assert_eq!(s.rows(), rows);
    }

    #[test]
    fn a_value_the_site_changed_or_removed_since_is_still_wiped() {
        let s = Space::new();
        s.site_storage();
        s.site_sets("gone", "old");
        s.deliver("a", &[], &[stored("token", "t"), stored("gone", "g")]);
        s.site_sets("token", "refreshed session");
        let conn = rusqlite::Connection::open(s.db()).unwrap();
        conn.execute("DELETE FROM data WHERE key = 'gone'", [])
            .unwrap();
        drop(conn);
        s.wipe_completely("a");
        assert_eq!(s.value("token"), None);
        assert_eq!(s.value("gone"), None, "what the site removed stays removed");
    }

    #[test]
    fn the_logins_backup_is_wiped_too() {
        let s = Space::new();
        s.user_saves("{mine}", "https://github.com", "octo", "old");
        let logins = [
            login("https://github.com", "octo", "new"),
            login("https://a.example", "a", "a"),
        ];
        let before = s.doc();
        s.deliver("a", &logins, &[]);
        let backup = s.profile().join(LOGINS_BACKUP);
        std::fs::copy(s.profile().join(LOGINS), &backup).unwrap();
        s.wipe_completely("a");
        let kept = read_logins(&backup).unwrap().unwrap();
        assert_eq!(kept["logins"], before["logins"]);
    }

    #[test]
    fn without_the_undo_log_only_unchanged_imports_are_deleted() {
        let s = Space::new();
        s.user_saves("{mine}", "https://mine.example", "me", "own");
        s.site_storage();
        s.deliver(
            "a",
            &[login("https://github.com", "octo", "gh")],
            &[stored("token", "t"), stored("changed", "t")],
        );
        s.site_sets("changed", "own");
        std::fs::remove_file(s.profile().join(UNDO_LOG)).unwrap();
        s.wipe_completely("a");
        assert_eq!(s.logins(), [row("https://mine.example", "me", "own")]);
        assert_eq!(s.value("token"), None);
        assert_eq!(s.rows().0.len(), 2, "theme and the changed value");
    }

    #[test]
    fn without_logins_json_and_the_undo_log_a_changed_backup_login_is_kept() {
        let s = Space::new();
        s.deliver(
            "a",
            &[
                login("https://same.example", "a", "a"),
                login("https://changed.example", "b", "b"),
            ],
            &[],
        );
        let mut doc = s.doc();
        let own = nss::sealed_field(&MASTER, &[0xf8; 16], b"own");
        logins_mut(&mut doc).unwrap()[1]["encryptedPassword"] = own.into();
        let changed = doc["logins"][1].clone();
        let backup = s.profile().join(LOGINS_BACKUP);
        std::fs::write(&backup, serde_json::to_vec(&doc).unwrap()).unwrap();
        std::fs::remove_file(s.profile().join(LOGINS)).unwrap();
        std::fs::remove_file(s.profile().join(UNDO_LOG)).unwrap();
        s.wipe_completely("a");
        let kept = read_logins(&backup).unwrap().unwrap();
        assert_eq!(kept["logins"], serde_json::json!([changed]));
    }

    #[test]
    fn an_unreadable_logins_backup_fails_the_wipe_before_anything_changes() {
        let s = Space::new();
        s.user_saves("{mine}", "https://github.com", "octo", "old");
        let before = s.doc();
        s.deliver("a", &[login("https://github.com", "octo", "new")], &[]);
        let path = s.profile().join(LOGINS);
        let backup = s.profile().join(LOGINS_BACKUP);
        let delivered = std::fs::read(&path).unwrap();
        std::fs::write(&backup, b"{broken").unwrap();
        assert!(!s.wipe("a").complete());
        assert_eq!(std::fs::read(&path).unwrap(), delivered);
        std::fs::write(&backup, &delivered).unwrap();
        s.wipe_completely("a");
        assert_eq!(s.doc()["logins"], before["logins"]);
        let kept = read_logins(&backup).unwrap().unwrap();
        assert_eq!(kept["logins"], before["logins"]);
    }

    /// Undoes a failed import the way the receiver does.
    fn undo_partial(s: &Space, record: &ImportRecord) {
        let host = crate::host::FakeHost::new();
        let report = s
            .ledgers
            .roll_back("firefox", record, s.home.path(), &host)
            .unwrap();
        assert!(report.complete(), "{:?}", report.errors);
        assert!(report.refused.is_empty(), "{:?}", report.refused);
    }

    /// The user's own values, equal to the ones about to be imported.
    fn own_equal_values(s: &Space) -> [LocalStorageItem; 2] {
        s.site_storage();
        let conn = rusqlite::Connection::open(s.db()).unwrap();
        for (key, value) in [("seen", "true"), ("prefs", "{}")] {
            conn.execute(
                "INSERT INTO data VALUES (?1, ?2, 1, 0, 42, ?3)",
                rusqlite::params![key, value.len() as i64, value.as_bytes()],
            )
            .unwrap();
        }
        [stored("seen", "true"), stored("prefs", "{}")]
    }

    /// Imports over the user's own equal values while another connection holds
    /// `lock`, then undoes what was ledgered (`ledgered` items).
    fn import_and_undo_under(lock: &str, ledgered: usize) {
        let s = Space::new();
        let items = own_equal_values(&s);
        let rows = s.rows();
        let conn = rusqlite::Connection::open(s.db()).unwrap();
        conn.execute_batch(lock).unwrap();
        let mut record = ImportRecord::default();
        install_local_storage(&s.profile(), &items, &mut record).unwrap_err();
        assert_eq!(record.firefox_items.len(), ledgered);
        assert_eq!(s.profile().join(UNDO_LOG).exists(), ledgered > 0);
        drop(conn);
        undo_partial(&s, &record);
        assert_eq!(s.rows(), rows);
        assert!(!s.profile().join(UNDO_LOG).exists());
    }

    #[test]
    fn undoing_an_import_into_a_locked_database_keeps_equal_user_values() {
        import_and_undo_under("BEGIN EXCLUSIVE", 0);
    }

    /// A reader lets the import write, but not commit.
    #[test]
    fn undoing_an_import_that_could_not_commit_keeps_equal_user_values() {
        import_and_undo_under("BEGIN; SELECT count(*) FROM data", 2);
    }

    #[test]
    fn an_import_that_cannot_save_the_undo_log_ledgers_nothing() {
        let s = Space::new();
        let items = own_equal_values(&s);
        s.user_saves("{mine}", "https://mine.example", "me", "own");
        let (doc, rows) = (s.doc(), s.rows());
        let mut record = ImportRecord::default();
        let _blocked = block_private_write(&s.profile().join(UNDO_LOG));
        assert!(UndoLog::load(&s.profile()).is_ok(), "only saving fails");
        install_local_storage(&s.profile(), &items, &mut record).unwrap_err();
        let logins = [login("https://github.com", "octo", "gh")];
        install_logins(&s.profile(), &logins, &mut record).unwrap_err();
        assert!(record.is_empty());
        undo_partial(&s, &record);
        assert_eq!(s.rows(), rows);
        assert_eq!(s.doc(), doc);
    }

    #[test]
    fn a_failed_import_leaves_no_new_database_behind() {
        let s = Space::new();
        // SQLite cannot open its journal, so the first write fails.
        let journal = s.db().with_extension("sqlite-journal");
        std::fs::create_dir_all(&journal).unwrap();
        let mut record = ImportRecord::default();
        install_local_storage(&s.profile(), &[stored("k", "v")], &mut record).unwrap_err();
        assert!(!s.db().exists());
        assert!(!s.profile().join(UNDO_LOG).exists());
        assert!(record.is_empty());
    }

    #[test]
    fn a_new_database_goes_when_the_undo_log_cannot_be_saved() {
        let s = Space::new();
        let storage = s.profile().join("storage");
        std::fs::create_dir(&storage).unwrap();
        let mut record = ImportRecord::default();
        let _blocked = block_private_write(&s.profile().join(UNDO_LOG));
        assert!(UndoLog::load(&s.profile()).is_ok(), "only saving fails");
        install_local_storage(&s.profile(), &[stored("k", "v")], &mut record).unwrap_err();
        assert!(!s.db().exists());
        assert!(record.firefox_items.is_empty());
        undo_partial(&s, &record);
        assert_eq!(std::fs::read_dir(&storage).unwrap().count(), 0);
        assert!(!s.profile().join(UNDO_LOG).exists());
    }

    #[test]
    fn a_store_whose_directory_became_a_file_is_gone_not_retried() {
        for created in [true, false] {
            let s = Space::new();
            if !created {
                s.site_storage();
            }
            s.deliver("a", &[], &[stored("token", "t")]);
            let storage = s.profile().join("storage");
            std::fs::remove_dir_all(&storage).unwrap();
            std::fs::write(&storage, b"mine").unwrap();
            let report = s.wipe("a");
            assert!(report.complete(), "{:?}", report.errors);
            assert_eq!(std::fs::read(&storage).unwrap(), b"mine");
            assert!(!s.profile().join(UNDO_LOG).exists());
        }
        let s = Space::new();
        s.deliver(
            "a",
            &[login("https://github.com", "octo", "gh")],
            &[stored("token", "t")],
        );
        std::fs::remove_dir_all(s.profile()).unwrap();
        std::fs::write(s.profile(), b"mine").unwrap();
        let report = s.wipe("a");
        assert!(report.complete(), "{:?}", report.errors);
        assert_eq!(std::fs::read(s.profile()).unwrap(), b"mine");
    }

    #[cfg(unix)]
    #[test]
    fn a_special_file_is_refused_instead_of_read() {
        let e = read_regular(Path::new("/dev/null")).unwrap_err();
        assert!(e.to_string().contains("not a regular file"), "{e}");
    }

    #[test]
    fn an_unreadable_logins_file_fails_the_import_and_is_left_alone() {
        for bad in [
            &b"{\"logins\": [{\"trunc"[..],
            b"",
            b"[]",
            b"{\"nextId\": 3}",
        ] {
            let s = Space::new();
            let path = s.profile().join(LOGINS);
            std::fs::write(&path, bad).unwrap();
            let mut record = ImportRecord::default();
            let logins = [login("https://github.com", "octo", "gh")];
            let e = install_logins(&s.profile(), &logins, &mut record).unwrap_err();
            assert!(e.to_string().contains("logins.json is not valid"), "{e}");
            assert!(record.is_empty());
            assert_eq!(std::fs::read(&path).unwrap(), bad);
        }
    }

    /// localStorage lands before the logins, so a bad `logins.json` must take
    /// it back out: nothing of a failed import is ledgered.
    #[test]
    fn an_import_that_fails_part_way_leaves_nothing_behind() {
        use cua_teleport_bundle::layout::firefox::{root_for, DEST_PROFILE};
        use cua_teleport_bundle::{local_storage, logins, Platform};
        let s = Space::new();
        let profile = s
            .home
            .path()
            .join(root_for(Platform::current()))
            .join("Profiles")
            .join(DEST_PROFILE);
        std::fs::create_dir_all(&profile).unwrap();
        key4(&profile);
        std::fs::write(profile.join(LOGINS), b"{broken").unwrap();
        let items = local_storage::serialize(&[stored("token", "t")]);
        let saved = logins::serialize(&[login("https://github.com", "octo", "gh")]);
        let bundle = crate::importers::fixtures::bundle(
            "firefox",
            &[
                (local_storage::LOCAL_STORAGE_ENTRY, 0o600, &items),
                (logins::LOGINS_ENTRY, 0o600, &saved),
            ],
        );
        let receiver = crate::Receiver::with_host(
            s.home.path().to_path_buf(),
            std::sync::Arc::new(crate::host::FakeHost::new()),
        );
        let e = receiver
            .import_bytes(
                &bundle,
                "firefox",
                false,
                &crate::Delivery {
                    ledgers: &s.ledgers,
                    import_id: "broken",
                    expires_at_ms: 0,
                },
            )
            .unwrap_err();
        assert!(e.to_string().contains("logins.json is not valid"), "{e}");
        assert_eq!(std::fs::read(profile.join(LOGINS)).unwrap(), b"{broken");
        let mut left: Vec<_> = std::fs::read_dir(&profile)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["key4.db", LOGINS]);
    }

    #[test]
    fn a_logins_path_that_is_not_a_file_fails_the_import_and_is_left_alone() {
        let s = Space::new();
        let path = s.profile().join(LOGINS);
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("mine"), b"own").unwrap();
        let mut record = ImportRecord::default();
        let logins = [login("https://github.com", "octo", "gh")];
        let e = install_logins(&s.profile(), &logins, &mut record).unwrap_err();
        assert!(e.to_string().contains("not a regular file"), "{e}");
        assert!(record.is_empty());
        assert!(!s.profile().join(UNDO_LOG).exists());
        assert_eq!(std::fs::read(path.join("mine")).unwrap(), b"own");
    }

    #[test]
    fn a_failed_wipe_keeps_the_ledger_and_a_retry_completes_it() {
        type Unblock = Box<dyn FnOnce()>;
        type Block = fn(&Space) -> Unblock;
        fn block_file(s: &Space, name: &str) -> Unblock {
            let blocked = block_private_write(&s.profile().join(name));
            Box::new(move || drop(blocked))
        }
        // Each makes one write fail; how many of the two items that keeps.
        let cases: [(&str, Block, usize); 3] = [
            // Fails both stores, after their items are already out.
            ("undo log", |s| block_file(s, UNDO_LOG), 2),
            ("logins", |s| block_file(s, LOGINS), 1),
            (
                "database journal",
                |s| {
                    let journal = s.db().with_extension("sqlite-journal");
                    std::fs::create_dir(&journal).unwrap();
                    Box::new(move || std::fs::remove_dir(journal).unwrap())
                },
                1,
            ),
        ];
        let logins = [login("https://github.com", "octo", "gh")];
        for (name, block, items) in cases {
            let s = Space::new();
            s.deliver("a", &logins, &[stored("token", "t")]);
            let unblock = block(&s);
            let report = s.wipe("a");
            assert!(!report.complete(), "{name}");
            assert_eq!(report.errors.len(), items, "{name}: {:?}", report.errors);
            let kept = s.ledgers.read("a").unwrap().expect("ledger kept");
            assert_eq!(kept.firefox_items.len(), items, "{name}");
            unblock();

            s.wipe_completely("a");
            assert!(!s.profile().join(LOGINS).exists());
            assert!(!s.profile().join("storage").exists(), "directories too");
            assert!(!s.profile().join(UNDO_LOG).exists());
        }
    }

    #[test]
    fn a_locked_database_keeps_the_ledger_until_it_is_free() {
        let s = Space::new();
        s.site_storage();
        s.deliver("a", &[], &[stored("token", "t")]);
        let conn = rusqlite::Connection::open(s.db()).unwrap();
        conn.execute_batch("BEGIN EXCLUSIVE").unwrap();
        assert!(!s.wipe("a").complete());
        assert_eq!(s.ledgers.read("a").unwrap().unwrap().firefox_items.len(), 1);
        drop(conn);
        s.wipe_completely("a");
        assert_eq!(s.value("token"), None);
    }

    #[test]
    fn origins_that_are_not_one_plain_directory_are_refused_before_any_write() {
        for bad in [
            "https://../../../../escape",
            "https://a.example/../../x",
            "https://a.example/path",
            "https://a.example\\x",
            "https://a.example\0",
            "https://a.example\n",
            "../x://a.example",
            "file:///home/../../x",
            "/etc",
            "..",
            ".",
            "",
        ] {
            let s = Space::new();
            let mut record = ImportRecord::default();
            let mut item = stored("k", "v");
            item.origin = bad.into();
            let items = [stored("token", "t"), item];
            let e = install_local_storage(&s.profile(), &items, &mut record).unwrap_err();
            assert!(
                e.to_string().contains("localStorage origin"),
                "{bad:?}: {e}"
            );
            assert!(record.is_empty());
            assert!(!s.profile().join("storage").exists());
        }
        for (origin, dir) in [
            ("https://a.example:8443", "https+++a.example+8443"),
            ("http://[::1]:80", "http+++[++1]+80"),
            ("file:///home/me/a.html", "file++++home+me+a.html"),
        ] {
            assert_eq!(origin_dir(origin).unwrap(), dir);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_store_is_never_written_through() {
        let s = Space::new();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(s.profile().join("storage")).unwrap();
        std::os::unix::fs::symlink(outside.path(), s.profile().join("storage/default")).unwrap();
        let mut record = ImportRecord::default();
        let e = install_local_storage(&s.profile(), &[stored("k", "v")], &mut record).unwrap_err();
        assert!(e.to_string().contains("symlink"), "{e}");
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
        assert!(record.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn logins_and_the_undo_log_are_private_files() {
        use std::os::unix::fs::PermissionsExt;
        let s = Space::new();
        s.deliver("a", &[login("https://github.com", "octo", "gh")], &[]);
        for name in [LOGINS, UNDO_LOG] {
            let meta = std::fs::metadata(s.profile().join(name)).unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o600, "{name}");
        }
    }
}
