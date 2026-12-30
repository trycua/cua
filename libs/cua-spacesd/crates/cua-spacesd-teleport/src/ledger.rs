// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What an import left in the guest, and how to take it back out.
//!
//! Every importer reports what it wrote into an [`ImportRecord`]: each file
//! it wrote and whether that file was new or replaced one (see
//! [`crate::backups`]), each directory it created (not ones that already
//! existed), each Keychain item it installed, and each cookie, saved login and
//! localStorage value it merged into a browser's own store. Nothing is inferred
//! after the fact.
//!
//! A successful import is persisted as a [`Ledger`] in a [`LedgerStore`]: one
//! JSON file per import, mode 0600, in a 0700 directory. The default root is
//! `<data_dir>/teleport/ledger`, on disk: what an import replaced must outlive
//! a reboot, and so must the record of where it belongs.
//!
//! Wiping a ledger ([`LedgerStore::wipe_and_forget`]) deletes the files the
//! import created, puts back the ones it replaced, removes the directories it
//! created and the Keychain items it installed, and `DELETE`s its cookie rows
//! out of a `Cookies` database that is itself untouched (never named in
//! `files`), through the injected [`HostEffects`]. It never follows a symlink
//! and refuses any path that is not strictly inside the destination home.
//!
//! Deliveries overlap, and are wiped in any order. Each has a number, so the
//! writes to one path form a stack across ledgers. Wiping the newest puts back
//! what it replaced. Wiping an older one leaves the live file alone and hands
//! what it had replaced to the delivery above it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use cua_chromium_storage::LocalStorageItem;

use crate::backups::{self, Backup, JournalLine, Vault};
use crate::host::HostEffects;
use crate::rows::{self, Cell, Cells};

/// Current ledger file format.
///
/// 2: a file says whether it was created or replaced one. Version 1 named
/// paths only; they read as created.
pub const LEDGER_VERSION: u32 = 2;

/// Whether a file an import wrote was there before.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileOrigin {
    /// It was not: a wipe deletes it.
    #[default]
    Created,
    /// It was, and this is the kept copy: a wipe puts it back.
    Replaced(Backup),
}

/// One file an import wrote or set aside.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "FileRefForm")]
pub struct FileRef {
    /// Absolute path.
    pub path: PathBuf,
    /// Number of the delivery that wrote it; a higher one wrote later.
    pub seq: u64,
    /// What was there before.
    pub origin: FileOrigin,
    /// What was there was part of a store of several files, which the
    /// delivery replaced as a whole ([`backups::companions`]).
    pub part: bool,
}

/// How a ledger file may spell a [`FileRef`].
#[derive(Deserialize)]
#[serde(untagged)]
enum FileRefForm {
    /// Version 1.
    Path(PathBuf),
    Full {
        path: PathBuf,
        seq: u64,
        origin: FileOrigin,
        part: bool,
    },
}

impl From<FileRefForm> for FileRef {
    fn from(form: FileRefForm) -> Self {
        match form {
            FileRefForm::Path(path) => Self {
                path,
                seq: 0,
                origin: FileOrigin::Created,
                part: false,
            },
            FileRefForm::Full {
                path,
                seq,
                origin,
                part,
            } => Self {
                path,
                seq,
                origin,
                part,
            },
        }
    }
}

/// A Keychain item an import installed (never its secret).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KeychainRef {
    /// Item service name.
    pub service: String,
    /// Item account name.
    pub account: String,
}

/// One cookie row an import wrote into an existing (not ledger-owned)
/// `Cookies` database, identified by the database's own uniqueness for a row:
/// enough for `wipe` to take out exactly this row later, or put back what it
/// replaced, without touching the database file itself or any other row in it,
/// pre-existing or from another import.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CookieRowRef {
    /// Absolute path of the `Cookies` database.
    pub db: PathBuf,
    /// `cookies.host_key`.
    pub host_key: String,
    /// `cookies.name`.
    pub name: String,
    /// `cookies.path`.
    pub path: String,
    /// The other columns of the database's unique index (a partitioned
    /// cookie has the same three above). Empty in older ledgers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub key: Cells,
    /// The row before the import; `None` when there was none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior: Option<Cells>,
}

impl CookieRowRef {
    /// The columns of `host_key`, `name` and `path` in Chromium's `cookies`.
    pub(crate) const COLUMNS: [&'static str; 3] = ["host_key", "name", "path"];
    /// The same in Firefox's `moz_cookies`.
    pub(crate) const FIREFOX_COLUMNS: [&'static str; 3] = ["host", "name", "path"];

    fn cells(&self, columns: [&str; 3]) -> Cells {
        full_key(columns, [&self.host_key, &self.name, &self.path], &self.key)
    }
}

/// A row's whole key: the columns every ledger names, then the further ones.
fn full_key(columns: [&str; 3], values: [&String; 3], further: &Cells) -> Cells {
    let named = columns
        .into_iter()
        .zip(values)
        .map(|(column, value)| (column.to_owned(), Cell::Text(value.clone())));
    named.chain(further.iter().cloned()).collect()
}

/// One saved login an import wrote into an existing `Login Data` database,
/// identified by the database's own uniqueness for a row, so `wipe` takes out
/// exactly this row, or puts back what it replaced.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LoginRowRef {
    /// Absolute path of the `Login Data` database.
    pub db: PathBuf,
    /// `logins.origin_url`.
    pub origin_url: String,
    /// `logins.username_value`.
    pub username_value: String,
    /// `logins.signon_realm`.
    pub signon_realm: String,
    /// The other columns of the database's unique index (the form's fields).
    /// Empty in older ledgers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub key: Cells,
    /// The row before the import; `None` when there was none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior: Option<Cells>,
}

impl LoginRowRef {
    /// The columns of `origin_url`, `username_value` and `signon_realm`.
    pub(crate) const COLUMNS: [&'static str; 3] = ["origin_url", "username_value", "signon_realm"];

    fn cells(&self) -> Cells {
        full_key(
            Self::COLUMNS,
            [&self.origin_url, &self.username_value, &self.signon_realm],
            &self.key,
        )
    }
}

/// A localStorage value from before an import. `Debug` never prints it.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct KeptValue(String);

impl KeptValue {
    fn new(item: &LocalStorageItem) -> serde_json::Result<Self> {
        serde_json::to_string(item).map(Self)
    }

    fn item(&self) -> serde_json::Result<LocalStorageItem> {
        serde_json::from_str(&self.0)
    }
}

impl std::fmt::Debug for KeptValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

/// The localStorage keys an import wrote into a Chromium `Local Storage`
/// LevelDB, so `wipe` can delete exactly those (hex, as LevelDB keys are
/// arbitrary bytes), or put back what they held, and leave the browser's own
/// values alone.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StorageKeysRef {
    /// Absolute path of the `Local Storage/leveldb` directory.
    pub db: PathBuf,
    /// Data keys and created `META:` keys, hex.
    pub keys: Vec<String>,
    /// By key, the values that were there before the import.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub prior: BTreeMap<String, KeptValue>,
}

/// One saved login or localStorage value an import wrote into a Firefox
/// profile. What it replaced is kept beside the profile's stores (see
/// [`crate::firefox_items`]), never here.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FirefoxItemRef {
    /// Absolute path of the profile directory.
    pub profile: PathBuf,
    /// The store inside the profile: `logins.json`, or an origin's
    /// `storage/default/<origin>/ls/data.sqlite`.
    pub store: PathBuf,
    /// The login's `guid`, or the localStorage key.
    pub key: String,
    /// This write's id in the profile's undo log.
    pub write_id: String,
    /// SHA-256 of what was written, hex.
    pub digest: String,
}

/// One item an import merged into a store that is not its own file.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemRef {
    /// A cookie.
    Cookie(CookieRowRef),
    /// A Chromium saved login.
    Login(LoginRowRef),
    /// Chromium localStorage values.
    Storage(StorageKeysRef),
    /// A Firefox login or localStorage value.
    Firefox(FirefoxItemRef),
}

impl ItemRef {
    /// The database file, or the LevelDB directory.
    fn store(&self) -> PathBuf {
        match self {
            Self::Cookie(r) => r.db.clone(),
            Self::Login(r) => r.db.clone(),
            Self::Storage(r) => r.db.clone(),
            Self::Firefox(r) => r.profile.join(&r.store),
        }
    }

    /// What tells the item apart from every other one, whoever wrote it. None
    /// for Firefox's: [`crate::firefox_items`] keeps its own stacks.
    fn ids(&self) -> Vec<ItemId> {
        match self {
            Self::Cookie(r) => vec![(r.db.clone(), r.cells(CookieRowRef::COLUMNS))],
            Self::Login(r) => vec![(r.db.clone(), r.cells())],
            Self::Storage(r) => {
                let keys = r.keys.iter();
                keys.map(|key| (r.db.clone(), storage_id(key))).collect()
            }
            Self::Firefox(_) => Vec::new(),
        }
    }

    /// The item as one item for each of its [`Self::ids`].
    fn split(self) -> Vec<Self> {
        let Self::Storage(mut r) = self else {
            return vec![self];
        };
        let keys = std::mem::take(&mut r.keys).into_iter();
        keys.map(|key| {
            let prior = r.prior.remove_entry(&key).into_iter().collect();
            Self::Storage(StorageKeysRef {
                db: r.db.clone(),
                keys: vec![key],
                prior,
            })
        })
        .collect()
    }

    /// What a [`Self::split`] item replaced.
    fn prior(&self) -> Prior {
        match self {
            Self::Cookie(r) => Prior::Row(r.prior.clone()),
            Self::Login(r) => Prior::Row(r.prior.clone()),
            Self::Storage(r) => Prior::Value(r.prior.values().next().cloned()),
            Self::Firefox(_) => Prior::Row(None),
        }
    }

    /// Changes what the item, or the one named `id` in it, replaced.
    fn set_prior(&mut self, id: &ItemId, prior: Prior) {
        match (self, prior) {
            (Self::Cookie(r), Prior::Row(row)) => r.prior = row,
            (Self::Login(r), Prior::Row(row)) => r.prior = row,
            (Self::Storage(r), Prior::Value(value)) => {
                let key = r.keys.iter().find(|key| storage_id(key) == id.1);
                match (key.cloned(), value) {
                    (Some(key), Some(value)) => drop(r.prior.insert(key, value)),
                    (Some(key), None) => drop(r.prior.remove(&key)),
                    (None, _) => {}
                }
            }
            _ => {}
        }
    }
}

/// See [`ItemRef::ids`]: the store, and the item's key in it.
type ItemId = (PathBuf, Cells);

fn storage_id(key: &str) -> Cells {
    vec![(String::new(), Cell::Text(key.to_owned()))]
}

/// What an item held before an import wrote it.
#[derive(Clone)]
enum Prior {
    Row(Option<Cells>),
    Value(Option<KeptValue>),
}

/// Puts `items` below what is in `beneath` already: they were written earlier,
/// so what they replaced is what comes back in the end.
fn lay_beneath(beneath: &mut Vec<ItemRef>, items: Vec<ItemRef>) {
    let mut known: HashMap<ItemId, usize> = HashMap::new();
    for (at, item) in beneath.iter().enumerate() {
        known.extend(item.ids().into_iter().map(|id| (id, at)));
    }
    for item in items.into_iter().flat_map(ItemRef::split) {
        let id = item.ids().pop();
        match id.as_ref().and_then(|id| known.get(id).map(|at| (id, *at))) {
            Some((id, at)) => beneath[at].set_prior(id, item.prior()),
            None if id.is_none() && beneath.contains(&item) => {}
            None => {
                known.extend(id.map(|id| (id, beneath.len())));
                beneath.push(item);
            }
        }
    }
}

/// What one import wrote, as reported by the importer while it wrote it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImportRecord {
    /// The delivery's number; 0 when it is not part of a [`LedgerStore`].
    pub seq: u64,
    /// Files written (created or replaced).
    pub files: Vec<FileRef>,
    /// Absolute paths of directories this import created, parents first.
    pub created_dirs: Vec<PathBuf>,
    /// Keychain items installed.
    pub keychain_items: Vec<KeychainRef>,
    /// Cookie rows written into an existing `Cookies` database (never
    /// ledgered as a whole file: an importer that owns the database will
    /// have already called [`Self::file_created`] for it, so this is only
    /// the merge case, into a database the import did not create).
    pub cookie_rows: Vec<CookieRowRef>,
    /// localStorage keys written into a `Local Storage` LevelDB.
    pub local_storage: Vec<StorageKeysRef>,
    /// Saved logins written into an existing `Login Data` database.
    pub login_rows: Vec<LoginRowRef>,
    /// Logins and localStorage values written into a Firefox profile.
    pub firefox_items: Vec<FirefoxItemRef>,
    /// Items of older, already wiped deliveries, in stores this one replaced:
    /// taken out once the store is back.
    pub beneath: Vec<ItemRef>,
    /// Where replaced files are kept; `None` refuses to replace any.
    pub(crate) vault: Option<Vault>,
    /// Things the user should be told about that did not fail the import
    /// (e.g. the app will ask once for a password). Reported back to the
    /// client, never ledgered.
    pub notices: Vec<String>,
}

impl ImportRecord {
    /// `std::fs::create_dir_all`, recording each directory that did not
    /// exist before.
    ///
    /// They are for their owner only (0700), so what a browser or a database
    /// adds to them beside the imported files is too.
    pub fn create_dir_all(&mut self, dir: &Path) -> io::Result<()> {
        self.create_dirs(dir, 0o700)
    }

    /// [`Self::create_dir_all`] for directories that others may look into.
    pub(crate) fn create_shared_dir_all(&mut self, dir: &Path) -> io::Result<()> {
        self.create_dirs(dir, 0o755)
    }

    fn create_dirs(&mut self, dir: &Path, mode: u32) -> io::Result<()> {
        if self.vault.as_ref().is_none_or(|v| v.home != dir) {
            self.guard(dir)?;
        }
        let mut missing = Vec::new();
        let mut cursor = Some(dir);
        while let Some(path) = cursor {
            if path.as_os_str().is_empty() || std::fs::symlink_metadata(path).is_ok() {
                break;
            }
            missing.push(path.to_path_buf());
            cursor = path.parent();
        }
        if let Some(vault) = &self.vault {
            for path in missing.iter().rev() {
                vault.journal(&[JournalLine::Directory(path.clone())], false)?;
            }
        }
        dir_builder(mode).create(dir)?;
        for path in missing.into_iter().rev() {
            if !self.created_dirs.contains(&path) {
                self.created_dirs.push(path);
            }
        }
        Ok(())
    }

    /// Refuses a destination that is, or is reached through, a symlink, or
    /// that lies outside the home or inside the ledger directory. Returns what
    /// is there.
    pub fn guard(&self, path: &Path) -> io::Result<Option<std::fs::Metadata>> {
        let refuse =
            |why: String| io::Error::new(io::ErrorKind::InvalidInput, format!("refused: {why}"));
        let Some(vault) = &self.vault else {
            return match std::fs::symlink_metadata(path) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    Err(refuse(format!("{} is a symlink", path.display())))
                }
                Ok(meta) => Ok(Some(meta)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e),
            };
        };
        let rel = confine(path, &vault.home)
            .map_err(|why| refuse(format!("{}: {why}", path.display())))?;
        if path.starts_with(&vault.ledgers) {
            return Err(refuse(format!(
                "{} is in the import ledger",
                path.display()
            )));
        }
        match probe(&vault.home, &rel) {
            Ok(Probe::Present(meta)) => Ok(Some(meta)),
            Ok(Probe::Missing) => Ok(None),
            Err(Blocked::Symlink(why)) => Err(refuse(why)),
            Err(Blocked::Io(why)) => Err(io::Error::other(why)),
        }
    }

    /// Writes `bytes` to `dest` atomically with permission bits `mode`
    /// (Unix), creating parent directories. A file that is there already is
    /// kept first, together with the files that belong to it
    /// ([`backups::companions`]), so a wipe puts it back.
    pub fn write_file(&mut self, dest: &Path, mode: u32, bytes: &[u8]) -> io::Result<()> {
        if let Some(parent) = dest.parent() {
            self.create_dir_all(parent)?;
        }
        self.guard(dest)?;
        let part = backups::is_part(dest)?;
        // Also around a new database: a stray log would be applied to it.
        let sqlite = backups::is_sqlite(dest) || backups::is_sqlite_content(bytes);
        for path in backups::companions(dest, sqlite)? {
            if !self.wrote(&path) {
                self.keep(&path, true)?;
                std::fs::remove_file(&path)?;
            }
        }
        if !self.wrote(dest) {
            self.keep(dest, part)?;
        }
        replace_with(dest, false, |file| {
            file.write_all(bytes)?;
            keep_owner(dest, file)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(std::fs::Permissions::from_mode(mode))?;
            }
            #[cfg(not(unix))]
            let _ = mode;
            Ok(())
        })
    }

    /// Records the file at `path`, which this import is about to change, and
    /// keeps a copy of it when there is one.
    fn keep(&mut self, path: &Path, part: bool) -> io::Result<()> {
        let origin = match self.guard(path)? {
            None => FileOrigin::Created,
            Some(_) => {
                let vault = self.vault.as_mut().ok_or_else(|| {
                    io::Error::other(format!(
                        "{} exists and there is nowhere to keep it",
                        path.display()
                    ))
                })?;
                FileOrigin::Replaced(vault.keep(path)?)
            }
        };
        self.note(path, origin, part)
    }

    fn note(&mut self, path: &Path, origin: FileOrigin, part: bool) -> io::Result<()> {
        let file = FileRef {
            path: path.to_path_buf(),
            seq: self.seq,
            origin,
            part,
        };
        if let Some(vault) = &self.vault {
            // The journal names a kept file before that file changes.
            let durable = file.origin != FileOrigin::Created;
            vault.journal(&[JournalLine::File(file.clone())], durable)?;
        }
        self.files.push(file);
        Ok(())
    }

    /// Names the temp files [`replace_with`] left beside this record's files
    /// when the process died in it: they hold what was being written.
    fn find_leftovers(&mut self) -> io::Result<()> {
        let mut names: BTreeMap<PathBuf, HashSet<OsString>> = BTreeMap::new();
        for file in &self.files {
            let prefix = file.path.with_extension(TEMP_EXTENSION);
            if let (Some(dir), Some(name)) = (prefix.parent(), prefix.file_name()) {
                let of_dir = names.entry(dir.to_path_buf()).or_default();
                of_dir.insert(name.to_owned());
            }
        }
        for (dir, prefixes) in names {
            let entries = match std::fs::read_dir(&dir) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    continue
                }
                entries => entries?,
            };
            for entry in entries {
                let entry = entry?;
                let ours = temp_prefix(&entry.file_name()).is_some_and(|p| prefixes.contains(p));
                if ours && entry.file_type()?.is_file() {
                    self.files.push(FileRef {
                        path: entry.path(),
                        seq: self.seq,
                        origin: FileOrigin::Created,
                        part: false,
                    });
                }
            }
        }
        Ok(())
    }

    /// Records a file this import created by other means than
    /// [`Self::write_file`]. It must not have been there before.
    pub fn file_created(&mut self, path: &Path) -> io::Result<()> {
        if self.wrote(path) {
            return Ok(());
        }
        self.note(path, FileOrigin::Created, false)
    }

    /// True if this import wrote the file at `path`.
    pub fn wrote(&self, path: &Path) -> bool {
        self.files.iter().any(|f| f.path == path)
    }

    /// Records an installed Keychain item.
    pub fn keychain_installed(&mut self, service: &str, account: &str) {
        let item = KeychainRef {
            service: service.to_owned(),
            account: account.to_owned(),
        };
        if !self.keychain_items.contains(&item) {
            self.keychain_items.push(item);
        }
    }

    /// Notes in the journal that a Keychain item is about to be installed, so an
    /// import that is cut off does not leave it behind.
    pub(crate) fn installing_keychain(&self, service: &str, account: &str) -> io::Result<()> {
        let Some(vault) = &self.vault else {
            return Ok(());
        };
        let item = KeychainRef {
            service: service.to_owned(),
            account: account.to_owned(),
        };
        vault.journal(&[JournalLine::Keychain(item)], true)
    }

    /// Records items this import merges into stores that are not its own. To be
    /// called before they are committed there: they are in the journal once
    /// this returns, so an import that is cut off can still be undone.
    pub(crate) fn merging(&mut self, items: Vec<ItemRef>) -> io::Result<()> {
        if let Some(vault) = &self.vault {
            let lines: Vec<_> = items.iter().cloned().map(JournalLine::Item).collect();
            vault.journal(&lines, true)?;
        }
        // Not one by one through `add_item`: a browser has thousands of cookies.
        let mut known: HashSet<ItemRef> = self.clone().take_items().into_iter().collect();
        let mut items = items;
        items.retain(|item| known.insert(item.clone()));
        self.put_items(items);
        Ok(())
    }

    /// Records localStorage keys that are about to be written into the LevelDB
    /// at `db` ([`Self::merging`]). `before` is what the store holds until
    /// `items` are written to it.
    pub(crate) fn writing_local_storage(
        &mut self,
        db: &Path,
        items: &[LocalStorageItem],
        before: Vec<LocalStorageItem>,
        written: &cua_chromium_storage::Written,
    ) -> io::Result<()> {
        type Key<'a> = (&'a str, &'a str, Option<&'a str>);
        fn key(item: &LocalStorageItem) -> Key<'_> {
            (&item.origin, &item.key, item.key_raw.as_deref())
        }
        let before: HashMap<Key<'_>, &LocalStorageItem> =
            before.iter().map(|item| (key(item), item)).collect();
        let mut prior = BTreeMap::new();
        // One key was written for each item, in their order.
        for (item, written) in items.iter().zip(&written.keys) {
            if let Some(old) = before.get(&key(item)) {
                prior.insert(hex::encode(written), KeptValue::new(old)?);
            }
        }
        let keys = written.keys.iter().chain(&written.meta_keys);
        let keys: Vec<String> = keys.map(hex::encode).collect();
        if keys.is_empty() {
            return Ok(());
        }
        let db = db.to_path_buf();
        self.merging(vec![ItemRef::Storage(StorageKeysRef { db, keys, prior })])
    }

    /// Adds an item merged into a store, unless it is here already.
    fn add_item(&mut self, item: ItemRef) {
        fn add<T: PartialEq>(to: &mut Vec<T>, item: T) {
            if !to.contains(&item) {
                to.push(item);
            }
        }
        match item {
            ItemRef::Cookie(r) => add(&mut self.cookie_rows, r),
            ItemRef::Login(r) => add(&mut self.login_rows, r),
            ItemRef::Firefox(r) => add(&mut self.firefox_items, r),
            ItemRef::Storage(r) => match self.local_storage.iter_mut().find(|x| x.db == r.db) {
                Some(x) => {
                    let mut prior = r.prior;
                    for key in r.keys {
                        if x.keys.contains(&key) {
                            continue;
                        }
                        x.prior.extend(prior.remove_entry(&key));
                        x.keys.push(key);
                    }
                }
                None => self.local_storage.push(r),
            },
        }
    }

    /// Puts back items that are known to be different ones.
    fn put_items(&mut self, items: Vec<ItemRef>) {
        for item in items {
            match item {
                ItemRef::Cookie(r) => self.cookie_rows.push(r),
                ItemRef::Login(r) => self.login_rows.push(r),
                ItemRef::Firefox(r) => self.firefox_items.push(r),
                storage @ ItemRef::Storage(_) => self.add_item(storage),
            }
        }
    }

    /// Takes out every item this import merged into a store.
    fn take_items(&mut self) -> Vec<ItemRef> {
        let cookies = std::mem::take(&mut self.cookie_rows);
        let logins = std::mem::take(&mut self.login_rows);
        let storage = std::mem::take(&mut self.local_storage);
        let firefox = std::mem::take(&mut self.firefox_items);
        cookies
            .into_iter()
            .map(ItemRef::Cookie)
            .chain(logins.into_iter().map(ItemRef::Login))
            .chain(storage.into_iter().map(ItemRef::Storage))
            .chain(firefox.into_iter().map(ItemRef::Firefox))
            .collect()
    }

    /// Adds everything in `earlier`, a record of the same import, that is not
    /// already here.
    fn merge(&mut self, mut earlier: ImportRecord) {
        for item in earlier.take_items() {
            self.add_item(item);
        }
        for item in earlier.beneath {
            if !self.beneath.contains(&item) {
                self.beneath.push(item);
            }
        }
        for f in earlier.files {
            if !self.wrote(&f.path) {
                self.files.push(f);
            }
        }
        for d in earlier.created_dirs {
            if !self.created_dirs.contains(&d) {
                self.created_dirs.push(d);
            }
        }
        for k in earlier.keychain_items {
            self.keychain_installed(&k.service, &k.account);
        }
    }

    /// True if a file, Firefox store or other created directory named here
    /// lies under `dir`.
    fn holds_under(&self, dir: &Path) -> bool {
        self.files.iter().any(|f| f.path.starts_with(dir))
            || self
                .firefox_items
                .iter()
                .any(|i| i.profile.join(&i.store).starts_with(dir))
            || self
                .created_dirs
                .iter()
                .any(|d| d != dir && d.starts_with(dir))
    }

    /// True if nothing was written.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
            && self.created_dirs.is_empty()
            && self.keychain_items.is_empty()
            && self.cookie_rows.is_empty()
            && self.local_storage.is_empty()
            && self.login_rows.is_empty()
            && self.firefox_items.is_empty()
            && self.beneath.is_empty()
    }
}

/// The persisted record of one committed import.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    /// Format version ([`LEDGER_VERSION`]).
    pub version: u32,
    /// Client-chosen import id.
    pub import_id: String,
    /// Provider that imported the bundle.
    pub provider: String,
    /// The delivery's number, 0 before version 2.
    #[serde(default)]
    pub seq: u64,
    /// Files written.
    pub files: Vec<FileRef>,
    /// Absolute paths of directories the import created.
    pub directories: Vec<PathBuf>,
    /// Keychain items installed.
    pub keychain_items: Vec<KeychainRef>,
    /// Cookie rows written into an existing `Cookies` database. `default`:
    /// a ledger from before this field existed names none, correctly (it
    /// predates row-level cookie tracking, not a ledger that lost rows).
    #[serde(default)]
    pub cookie_rows: Vec<CookieRowRef>,
    /// localStorage keys written into a `Local Storage` LevelDB.
    #[serde(default)]
    pub local_storage: Vec<StorageKeysRef>,
    /// Saved logins written into an existing `Login Data` database.
    #[serde(default)]
    pub login_rows: Vec<LoginRowRef>,
    /// Logins and localStorage values written into a Firefox profile.
    #[serde(default)]
    pub firefox_items: Vec<FirefoxItemRef>,
    /// See [`ImportRecord::beneath`].
    #[serde(default)]
    pub beneath: Vec<ItemRef>,
    /// What an earlier wipe could not undo: only the entries named here are
    /// left, the files beside them have been dealt with.
    #[serde(default)]
    pub partly_wiped: bool,
    /// Unix ms after which the import is wiped; 0 = never.
    pub expires_at_ms: u64,
    /// Unix ms of the import.
    pub imported_at_ms: u64,
}

impl Ledger {
    /// A ledger for `record`.
    pub fn new(
        import_id: &str,
        provider: &str,
        record: &ImportRecord,
        expires_at_ms: u64,
        imported_at_ms: u64,
    ) -> Self {
        Self {
            version: LEDGER_VERSION,
            import_id: import_id.to_owned(),
            provider: provider.to_owned(),
            seq: record.seq,
            files: record.files.clone(),
            directories: record.created_dirs.clone(),
            keychain_items: record.keychain_items.clone(),
            cookie_rows: record.cookie_rows.clone(),
            local_storage: record.local_storage.clone(),
            login_rows: record.login_rows.clone(),
            firefox_items: record.firefox_items.clone(),
            beneath: record.beneath.clone(),
            partly_wiped: false,
            expires_at_ms,
            imported_at_ms,
        }
    }

    /// The ledger as a record.
    pub fn record(&self) -> ImportRecord {
        ImportRecord {
            seq: self.seq,
            files: self.files.clone(),
            created_dirs: self.directories.clone(),
            keychain_items: self.keychain_items.clone(),
            cookie_rows: self.cookie_rows.clone(),
            local_storage: self.local_storage.clone(),
            login_rows: self.login_rows.clone(),
            firefox_items: self.firefox_items.clone(),
            beneath: self.beneath.clone(),
            vault: None,
            notices: Vec::new(),
        }
    }

    /// Every item merged into a store, to look at or change.
    fn take_items(&mut self) -> Vec<ItemRef> {
        let mut record = ImportRecord {
            cookie_rows: std::mem::take(&mut self.cookie_rows),
            login_rows: std::mem::take(&mut self.login_rows),
            local_storage: std::mem::take(&mut self.local_storage),
            firefox_items: std::mem::take(&mut self.firefox_items),
            ..ImportRecord::default()
        };
        record.take_items()
    }

    /// Puts back what [`Self::take_items`] took.
    fn put_items(&mut self, items: impl IntoIterator<Item = ItemRef>) {
        for item in items {
            match item {
                ItemRef::Cookie(r) => self.cookie_rows.push(r),
                ItemRef::Login(r) => self.login_rows.push(r),
                ItemRef::Storage(r) => self.local_storage.push(r),
                ItemRef::Firefox(r) => self.firefox_items.push(r),
            }
        }
    }

    /// True once `expires_at_ms` is set and not after `now_ms`.
    pub fn expired(&self, now_ms: u64) -> bool {
        self.expires_at_ms != 0 && self.expires_at_ms <= now_ms
    }
}

/// A ledger file that could not be read or parsed. It stays on disk.
#[derive(Debug)]
pub struct UnreadableLedger {
    /// The file.
    pub path: PathBuf,
    /// Why.
    pub error: String,
}

/// One JSON file per import under a 0700 directory, and the files those
/// imports replaced in `backups/` below it.
#[derive(Clone, Debug)]
pub struct LedgerStore {
    root: PathBuf,
    /// Held while a delivery lands or is taken back, by every clone: two of
    /// them may touch the same files and each other's ledgers.
    changes: Arc<Mutex<()>>,
}

/// Where ledgers were kept before version 2 when `/run/cua` was writable.
pub const LEGACY_ROOT: &str = "/run/cua/teleport-ledger";

/// Reads a regular file without following symlinks or blocking on a FIFO.
fn read_regular(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    backups::open_regular(path)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

impl LedgerStore {
    /// A store rooted at `root` (created 0700 on first write).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            changes: Arc::default(),
        }
    }

    /// `<data_dir>/teleport/ledger`.
    pub fn default_root(data_dir: &Path) -> PathBuf {
        data_dir.join("teleport").join("ledger")
    }

    /// Moves the ledgers an older version kept in `old` here.
    pub fn adopt(&self, old: &Path) -> io::Result<()> {
        let _changes = self.lock();
        let meta = match std::fs::symlink_metadata(old) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("legacy ledger root {} is not a directory", old.display()),
            ));
        }
        #[cfg(unix)]
        let euid = {
            use std::os::unix::fs::MetadataExt;
            match std::fs::symlink_metadata(&self.root) {
                Ok(root_meta) if root_meta.file_type().is_symlink() || !root_meta.is_dir() => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("ledger root {} is not a directory", self.root.display()),
                    ));
                }
                Ok(root_meta) if (meta.dev(), meta.ino()) == (root_meta.dev(), root_meta.ino()) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("legacy ledger root {} is the active store", old.display()),
                    ));
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            // SAFETY: geteuid has no preconditions and cannot fail.
            let euid = unsafe { libc::geteuid() };
            if meta.uid() != euid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "legacy ledger root {} is owned by uid {}, expected {euid}",
                        old.display(),
                        meta.uid()
                    ),
                ));
            }
            euid
        };
        #[cfg(not(unix))]
        if old == self.root {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("legacy ledger root {} is the active store", old.display()),
            ));
        }
        let old = Self::new(old);
        let (ledgers, unreadable) = old.list();
        for ledger in ledgers {
            let src = old.path_for(&ledger.import_id);
            let entry_meta = match std::fs::symlink_metadata(&src) {
                Ok(entry_meta) => entry_meta,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if entry_meta.file_type().is_symlink() || !entry_meta.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("legacy ledger {} is not a regular file", src.display()),
                ));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if entry_meta.uid() != euid {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "legacy ledger {} is owned by uid {}, expected {euid}",
                            src.display(),
                            entry_meta.uid()
                        ),
                    ));
                }
            }
            if self.read(&ledger.import_id)?.is_none() {
                self.write(&ledger)?;
            }
            old.remove(&ledger.import_id)?;
        }
        if let Some(first) = unreadable.first() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {}", first.path.display(), first.error),
            ));
        }
        Ok(())
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, ()> {
        self.changes.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn backups(&self) -> PathBuf {
        self.root.join("backups")
    }

    /// The root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Where the ledger for `import_id` lives: the id is hashed, so any id
    /// maps to one safe file name.
    pub fn path_for(&self, import_id: &str) -> PathBuf {
        let digest = Sha256::digest(import_id.as_bytes());
        self.root.join(format!("{}.json", hex::encode(digest)))
    }

    fn ensure_root(&self) -> io::Result<()> {
        if let Ok(meta) = std::fs::symlink_metadata(&self.root) {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(io::Error::other(format!(
                    "ledger root {} is not a directory",
                    self.root.display()
                )));
            }
        } else {
            create_private_dir_all(&self.root)?;
        }
        set_mode(&self.root, 0o700)
    }

    /// Writes (replaces) a ledger atomically: a 0600 temp file created with
    /// `O_EXCL`, then renamed over the old one.
    pub fn write(&self, ledger: &Ledger) -> io::Result<()> {
        self.ensure_root()?;
        let json = serde_json::to_vec_pretty(ledger).map_err(io::Error::other)?;
        write_private_atomic(&self.path_for(&ledger.import_id), &json)
    }

    /// The ledger for `import_id`: `Ok(None)` when there is none, `Err` when
    /// it exists but cannot be read.
    pub fn read(&self, import_id: &str) -> io::Result<Option<Ledger>> {
        let path = self.path_for(import_id);
        match read_regular(&path) {
            Ok(bytes) => {
                let ledger: Ledger = serde_json::from_slice(&bytes).map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("{}: {e}", path.display()),
                    )
                })?;
                if ledger.import_id != import_id {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("{}: names another import", path.display()),
                    ));
                }
                Ok(Some(ledger))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Every ledger, plus the files that could not be read (left in place).
    pub fn list(&self) -> (Vec<Ledger>, Vec<UnreadableLedger>) {
        let mut ledgers = Vec::new();
        let mut unreadable = Vec::new();
        let entries = match std::fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return (ledgers, unreadable),
            Err(e) => {
                unreadable.push(UnreadableLedger {
                    path: self.root.clone(),
                    error: e.to_string(),
                });
                return (ledgers, unreadable);
            }
        };
        // Bounded: a ledger directory holds one file per live import.
        for entry in entries.take(100_000) {
            let path = match entry {
                Ok(entry) => entry.path(),
                Err(e) => {
                    unreadable.push(UnreadableLedger {
                        path: self.root.clone(),
                        error: e.to_string(),
                    });
                    continue;
                }
            };
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let parsed = read_regular(&path)
                .map_err(|e| e.to_string())
                .and_then(|bytes| {
                    serde_json::from_slice::<Ledger>(&bytes).map_err(|e| e.to_string())
                })
                .and_then(|ledger| {
                    if self.path_for(&ledger.import_id) == path {
                        Ok(ledger)
                    } else {
                        Err("file name does not match its import id".to_owned())
                    }
                });
            match parsed {
                Ok(ledger) => ledgers.push(ledger),
                Err(error) => unreadable.push(UnreadableLedger { path, error }),
            }
        }
        ledgers.sort_by(|a, b| a.import_id.cmp(&b.import_id));
        (ledgers, unreadable)
    }

    /// Removes the ledger for `import_id` (missing is fine).
    pub fn remove(&self, import_id: &str) -> io::Result<()> {
        let path = self.path_for(import_id);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refused: {} is a symlink", path.display()),
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        }
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

/// What [`wipe`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WipeReport {
    /// Paths removed (files, and created directories left empty).
    pub removed_paths: Vec<PathBuf>,
    /// Files put back to what they were before the import.
    pub restored_paths: Vec<PathBuf>,
    /// Keychain items removed.
    pub keychain_items_removed: u32,
    /// Cookie rows deleted from an existing `Cookies` database, or put back (the
    /// database itself is never in `removed_paths`: it was not this
    /// import's file to remove).
    pub cookie_rows_removed: u32,
    /// localStorage values deleted, or put back to what they were before
    /// the import.
    pub local_storage_keys_removed: u32,
    /// Saved logins deleted, or put back to what they were before the import.
    pub login_rows_removed: u32,
    /// Ledgered paths refused (outside the home, `..`, symlinks), with why.
    /// Not retried: a refused entry is not trusted. The exception is a file
    /// that replaced one of the user's, which also stays in `failed` so the
    /// kept original is not lost.
    pub refused: Vec<(PathBuf, String)>,
    /// Entries that failed for an I/O reason and should be retried.
    pub failed: ImportRecord,
    /// Their errors, for logging (paths only, never contents).
    pub errors: Vec<String>,
}

impl WipeReport {
    /// True when nothing is left to retry.
    pub fn complete(&self) -> bool {
        self.failed.is_empty()
    }
}

/// Why a ledgered path may not be touched.
fn confine(path: &Path, dest_home: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err("not an absolute path".into());
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err("contains '.' or '..'".into());
    }
    let rel = path
        .strip_prefix(dest_home)
        .map_err(|_| format!("outside the destination home {}", dest_home.display()))?;
    if rel.as_os_str().is_empty() {
        return Err("is the destination home itself".into());
    }
    Ok(rel.to_path_buf())
}

pub(crate) enum Probe {
    /// The path (or one of its parents) is gone.
    Missing,
    /// A plain file or directory, reached without crossing a symlink.
    Present(std::fs::Metadata),
}

/// Why [`probe`] could not reach a path.
pub(crate) enum Blocked {
    /// It crosses a symlink: never touched.
    Symlink(String),
    /// It could not be looked at (permissions, I/O): worth a retry.
    Io(String),
}

impl std::fmt::Display for Blocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Symlink(why) | Self::Io(why) => f.write_str(why),
        }
    }
}

/// Walks from `dest_home` down to `path` with `lstat`, refusing any symlink
/// on the way or at the end.
pub(crate) fn probe(dest_home: &Path, rel: &Path) -> Result<Probe, Blocked> {
    let mut cursor = dest_home.to_path_buf();
    let count = rel.components().count();
    for (i, part) in rel.components().enumerate() {
        cursor.push(part);
        match std::fs::symlink_metadata(&cursor) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(Blocked::Symlink(format!(
                    "{} is a symlink",
                    cursor.display()
                )));
            }
            Ok(meta) if i + 1 == count => return Ok(Probe::Present(meta)),
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Ok(Probe::Missing),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Probe::Missing),
            Err(e) => return Err(Blocked::Io(format!("{}: {e}", cursor.display()))),
        }
    }
    Ok(Probe::Missing)
}

/// What to do with one ledgered path.
enum Access {
    /// It is there, of the expected kind.
    Present,
    /// It is gone.
    Missing,
    /// Not to be touched; reported in [`WipeReport::refused`].
    Refused,
    /// It could not be checked; the caller keeps its entry for a retry.
    Failed,
}

/// Checks a ledgered path before anything touches it. `expected` names what
/// the ledger says it is, for the report.
fn access(
    report: &mut WipeReport,
    path: &Path,
    dest_home: &Path,
    is_dir: bool,
    expected: &str,
) -> Access {
    let rel = match confine(path, dest_home) {
        Ok(rel) => rel,
        Err(why) => {
            report.refused.push((path.to_path_buf(), why));
            return Access::Refused;
        }
    };
    match probe(dest_home, &rel) {
        Ok(Probe::Missing) => Access::Missing,
        Ok(Probe::Present(meta)) if meta.is_dir() == is_dir => Access::Present,
        Ok(Probe::Present(_)) => {
            let found = if is_dir { "file" } else { "directory" };
            report.refused.push((
                path.to_path_buf(),
                format!("ledgered as {expected} but is a {found}"),
            ));
            Access::Refused
        }
        Err(Blocked::Symlink(why)) => {
            report.refused.push((path.to_path_buf(), why));
            Access::Refused
        }
        Err(Blocked::Io(why)) => {
            report.errors.push(why);
            Access::Failed
        }
    }
}

/// Opens an existing database so that what is deleted from it is overwritten:
/// SQLite otherwise leaves a deleted row's content in the file, where a wiped
/// session could still be read.
fn open_for_wipe(db: &Path) -> rusqlite::Result<rusqlite::Connection> {
    let conn =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.query_row("PRAGMA secure_delete = ON", [], |_| Ok(()))?;
    Ok(conn)
}

/// Takes exactly one row out of the database's cookies, or puts back what it
/// replaced. A row that is not there (already gone, or never written -- a
/// retried wipe) is not an error: it stays away.
fn undo_cookie_row(row: &CookieRowRef) -> rusqlite::Result<usize> {
    let conn = open_for_wipe(&row.db)?;
    // A Firefox `cookies.sqlite` names its table and columns differently.
    let (table, columns) = if conn.table_exists(None, "moz_cookies").unwrap_or(false) {
        ("moz_cookies", CookieRowRef::FIREFOX_COLUMNS)
    } else {
        ("cookies", CookieRowRef::COLUMNS)
    };
    rows::undo(&conn, table, &row.cells(columns), row.prior.as_ref())
}

/// [`undo_cookie_row`] for a saved login in a `Login Data` database.
fn undo_login_row(row: &LoginRowRef) -> rusqlite::Result<usize> {
    let conn = open_for_wipe(&row.db)?;
    rows::undo(&conn, "logins", &row.cells(), row.prior.as_ref())
}

/// Deletes the ledgered keys from a LevelDB, or puts back what they held. A
/// value that is gone by now stays gone. Returns how many changed.
fn undo_storage_keys(r: &StorageKeysRef) -> io::Result<usize> {
    let error = |e: cua_chromium_storage::Error| io::Error::other(e.to_string());
    let mut restore = Vec::new();
    if !r.prior.is_empty() {
        type Key = (String, String, Option<String>);
        let key =
            |i: &LocalStorageItem| -> Key { (i.origin.clone(), i.key.clone(), i.key_raw.clone()) };
        let there = cua_chromium_storage::read(&r.db).map_err(error)?;
        let there: HashSet<Key> = there.iter().map(key).collect();
        for kept in r.prior.values() {
            let item = kept.item()?;
            if there.contains(&key(&item)) {
                restore.push(item);
            }
        }
        cua_chromium_storage::write(&r.db, &restore, crate::cookies::chrome_now_utc())
            .map_err(error)?;
    }
    let new = r.keys.iter().filter(|key| !r.prior.contains_key(*key));
    let new: Vec<Vec<u8>> = new.filter_map(|key| hex::decode(key).ok()).collect();
    let deleted = cua_chromium_storage::delete(&r.db, &new).map_err(error)?;
    Ok(restore.len() + deleted)
}

/// Takes the ledgered logins and localStorage values out of Firefox profiles,
/// one store at a time. A store that fails keeps all its entries for a retry.
fn wipe_firefox_items(ledger: &ImportRecord, dest_home: &Path, report: &mut WipeReport) {
    use crate::firefox_items::{undo_items, StoreKind};

    let mut stores: std::collections::BTreeMap<(&Path, &Path), Vec<&FirefoxItemRef>> =
        Default::default();
    for item in &ledger.firefox_items {
        stores
            .entry((&item.profile, &item.store))
            .or_default()
            .push(item);
    }
    for ((profile, store), items) in stores {
        let path = profile.join(store);
        let Some(kind) = StoreKind::of(store) else {
            let why = "not a Firefox logins or localStorage store".to_owned();
            report.refused.push((path, why));
            continue;
        };
        match access(report, &path, dest_home, false, "a Firefox store") {
            // A missing store may still have a backup copy and undo entries.
            Access::Present | Access::Missing => match undo_items(profile, store, kind, &items) {
                Ok(undone) => {
                    match kind {
                        StoreKind::Logins => report.login_rows_removed += undone.items,
                        StoreKind::LocalStorage => {
                            report.local_storage_keys_removed += undone.items
                        }
                    }
                    if undone.store_removed {
                        report.removed_paths.push(path);
                    }
                    continue;
                }
                Err(e) => report.errors.push(format!("{}: {e}", path.display())),
            },
            Access::Failed => {}
            Access::Refused => continue,
        }
        report
            .failed
            .firefox_items
            .extend(items.into_iter().cloned());
    }
}

/// The other ledgers in a store, while one delivery is taken out from among
/// them.
struct Pool {
    ledgers: Vec<Ledger>,
    changed: BTreeSet<usize>,
    /// Who wrote each path: delivery number, position in `ledgers`.
    writers: HashMap<PathBuf, Vec<(u64, usize)>>,
    /// Who wrote each item merged into a store, likewise.
    item_writers: HashMap<ItemId, Vec<(u64, usize)>>,
}

impl Pool {
    fn new(ledgers: Vec<Ledger>) -> Self {
        let mut writers: HashMap<PathBuf, Vec<(u64, usize)>> = HashMap::new();
        let mut item_writers: HashMap<ItemId, Vec<(u64, usize)>> = HashMap::new();
        for (at, ledger) in ledgers.iter().enumerate() {
            for f in &ledger.files {
                writers.entry(f.path.clone()).or_default().push((f.seq, at));
            }
            for id in ledger.record().take_items().iter().flat_map(ItemRef::ids) {
                item_writers.entry(id).or_default().push((ledger.seq, at));
            }
        }
        Self {
            ledgers,
            changed: BTreeSet::new(),
            writers,
            item_writers,
        }
    }

    fn edit(&mut self, at: usize) -> &mut Ledger {
        self.changed.insert(at);
        &mut self.ledgers[at]
    }

    /// The delivery that wrote over `file` next, itself or the store it is
    /// part of. An equal number is the same write, already handed over by a
    /// wipe that was cut off.
    fn over(&self, file: &FileRef) -> Option<(u64, usize)> {
        let itself = self.writers.get(&file.path).into_iter().flatten();
        let store = backups::anchor(&file.path).filter(|_| file.part);
        let store = store.iter().filter_map(|p| self.writers.get(p)).flatten();
        itself
            .filter(|(seq, _)| *seq >= file.seq)
            .chain(store.filter(|(seq, _)| *seq > file.seq))
            .min()
            .copied()
    }

    /// The first delivery after `seq` that replaced the store at `store`.
    fn over_store(&self, seq: u64, store: &Path) -> Option<(u64, usize)> {
        let files = self
            .ledgers
            .iter()
            .enumerate()
            .flat_map(|(at, l)| l.files.iter().map(move |f| (f.seq, at, &f.path)));
        files
            .filter(|(s, _, path)| *s > seq && path.starts_with(store))
            .map(|(s, at, _)| (s, at))
            .min()
    }

    /// The first delivery that wrote the item `id` after `seq` and, when the
    /// store it is in was replaced since, before that.
    fn over_item(&self, id: &ItemId, seq: u64, replaced: Option<u64>) -> Option<usize> {
        let writers = self.item_writers.get(id)?.iter();
        writers
            .filter(|(s, _)| *s > seq && replaced.is_none_or(|r| *s < r))
            .min()
            .map(|(_, at)| *at)
    }

    /// Forgets the items that deliveries after `seq` merged into a store which
    /// is no longer there: they went with it, and what they replaced belonged
    /// to it. `in_store` says so of a store's path. Firefox's own items have
    /// an undo log that knows better.
    fn forget_items(&mut self, seq: u64, in_store: impl Fn(&Path) -> bool) {
        for at in 0..self.ledgers.len() {
            let ledger = &self.ledgers[at];
            let gone =
                |item: &ItemRef| !matches!(item, ItemRef::Firefox(_)) && in_store(&item.store());
            if ledger.seq <= seq || !ledger.record().take_items().iter().any(gone) {
                continue;
            }
            let ledger = self.edit(at);
            let mut items = ledger.take_items();
            items.retain(|item| !gone(item));
            ledger.put_items(items);
        }
    }

    /// A store of `record` that a newer delivery replaced comes back as it was
    /// before `record`: items merged in between were only in the version that
    /// is dropped.
    fn forget_replaced_items(&mut self, record: &ImportRecord) {
        for file in &record.files {
            let Some((replaced, at)) = self.over(file).filter(|(seq, _)| *seq > file.seq) else {
                continue;
            };
            let in_store = |store: &Path| holds_store(store, &file.path);
            for other in 0..self.ledgers.len() {
                let seq = self.ledgers[other].seq;
                if other == at || seq <= file.seq || seq >= replaced {
                    continue;
                }
                let mut items = self.ledgers[other].take_items();
                let count = items.len();
                items.retain(|i| matches!(i, ItemRef::Firefox(_)) || !in_store(&i.store()));
                if items.len() < count {
                    self.changed.insert(other);
                }
                self.ledgers[other].put_items(items);
            }
            let beneath = &self.ledgers[at].beneath;
            if beneath.iter().any(|i| in_store(&i.store())) {
                self.edit(at).beneath.retain(|i| !in_store(&i.store()));
            }
        }
    }

    /// Takes out of `record` what newer deliveries lie on, and gives it to
    /// them. What stays in `record` is live. Can be repeated.
    fn hand_over(&mut self, record: &mut ImportRecord) {
        self.forget_replaced_items(record);
        let mut above: HashMap<PathBuf, Option<(u64, usize)>> = HashMap::new();
        let mut beneath: BTreeMap<usize, Vec<ItemRef>> = BTreeMap::new();
        let mut priors: BTreeMap<usize, HashMap<ItemId, Prior>> = BTreeMap::new();
        let own = record.take_items().into_iter().flat_map(ItemRef::split);
        let own: Vec<_> = own.map(|i| (i, true)).collect();
        let older = std::mem::take(&mut record.beneath);
        let mut live = Vec::new();
        for (item, own) in own.into_iter().chain(older.into_iter().map(|i| (i, false))) {
            let store = item.store();
            let at = *above
                .entry(store.clone())
                .or_insert_with(|| self.over_store(record.seq, &store));
            // A newer delivery wrote the same item: it now replaces what this
            // one did.
            let id = item.ids().pop().filter(|_| own);
            let over = id.and_then(|id| {
                let over = self.over_item(&id, record.seq, at.map(|(seq, _)| seq));
                over.map(|over| (id, over))
            });
            if let Some((id, over)) = over {
                priors.entry(over).or_default().insert(id, item.prior());
                continue;
            }
            match at {
                // It was in this delivery's own version of the store, which
                // goes with the hand-over of that file below.
                Some(_) if own && record.files.iter().any(|f| f.path.starts_with(&store)) => {}
                Some((_, at)) => beneath.entry(at).or_default().push(item),
                None if own => live.push(item),
                None => record.beneath.push(item),
            }
        }
        record.put_items(live);
        for (at, items) in beneath {
            lay_beneath(&mut self.edit(at).beneath, items);
        }
        for (at, priors) in priors {
            let ledger = self.edit(at);
            let mut items = ledger.take_items();
            for item in &mut items {
                for id in item.ids() {
                    if let Some(prior) = priors.get(&id) {
                        item.set_prior(&id, prior.clone());
                    }
                }
            }
            ledger.put_items(items);
        }
        let written: HashSet<PathBuf> = record.files.iter().map(|f| f.path.clone()).collect();
        let mut handed = HashSet::new();
        for file in std::mem::take(&mut record.files) {
            let Some((seq, at)) = self.over(&file) else {
                record.files.push(file);
                continue;
            };
            let above = self.edit(at);
            match above.files.iter_mut().find(|f| f.path == file.path) {
                Some(f) => f.origin = file.origin,
                None => above.files.push(FileRef {
                    path: file.path.clone(),
                    seq,
                    origin: file.origin,
                    part: file.part,
                }),
            }
            handed.insert((at, file.path));
        }
        // Files the app had added to a store of this delivery were kept by the
        // one that replaced that store, but are not part of what comes back.
        for at in handed.iter().map(|(at, _)| *at).collect::<BTreeSet<_>>() {
            for file in &mut self.edit(at).files {
                let of_this_store =
                    || backups::anchor(&file.path).is_some_and(|a| handed.contains(&(at, a)));
                if file.part && !written.contains(&file.path) && of_this_store() {
                    file.origin = FileOrigin::Created;
                }
            }
        }
    }

    /// Gives the stores `record` created, and others have merged items into
    /// since, to one of those. The items of `record` itself are taken out one
    /// by one.
    ///
    /// Likewise the Keychain items others still need: one a newer delivery has
    /// installed over, and the key an app encrypts all its sessions with, which
    /// only the delivery that made it names.
    fn hand_over_shared_stores(&mut self, record: &mut ImportRecord, provider: &str) {
        for item in std::mem::take(&mut record.keychain_items) {
            let needs = |l: &Ledger| {
                (l.seq > record.seq && l.keychain_items.contains(&item))
                    || (l.provider == provider && item.service.ends_with(" Safe Storage"))
            };
            match self.ledgers.iter().position(needs) {
                Some(at) if self.ledgers[at].keychain_items.contains(&item) => {}
                Some(at) => self.edit(at).keychain_items.push(item),
                None => record.keychain_items.push(item),
            }
        }
        let stores = |record: ImportRecord| {
            let mut record = record;
            let items = record.take_items();
            items.iter().map(ItemRef::store).collect::<HashSet<_>>()
        };
        let own = stores(record.clone());
        if own.is_empty() {
            return;
        }
        let theirs: Vec<_> = self.ledgers.iter().map(|l| stores(l.record())).collect();
        for file in std::mem::take(&mut record.files) {
            let shared = own
                .iter()
                .filter(|s| file.origin == FileOrigin::Created && file.path.starts_with(s))
                .find_map(|s| theirs.iter().position(|t| t.contains(s)));
            match shared {
                Some(at) => self.edit(at).files.push(file),
                None => record.files.push(file),
            }
        }
    }
}

/// True if the store at `store` goes when the file at `path` does: it is that
/// database, or a LevelDB directory with that file.
fn holds_store(store: &Path, path: &Path) -> bool {
    path == store
        || (path.parent() == Some(store)
            && backups::anchor(path).is_some_and(|a| a.ends_with("CURRENT")))
}

/// Undoes one file entry.
fn wipe_file(file: &FileRef, backups: &Path, dest_home: &Path, report: &mut WipeReport) {
    let path = &file.path;
    let found = access(report, path, dest_home, false, "a file");
    let done = match (&file.origin, found) {
        (FileOrigin::Created, Access::Missing | Access::Refused) => return,
        // The original is not given up: it goes back once the path is clear.
        (_, Access::Refused | Access::Failed) => {
            report.failed.files.push(file.clone());
            return;
        }
        (FileOrigin::Created, Access::Present) => match std::fs::remove_file(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            removed => removed.map(|()| &mut report.removed_paths),
        },
        (FileOrigin::Replaced(backup), Access::Present | Access::Missing) => path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| backup.restore(backups, path))
            .map(|()| &mut report.restored_paths),
    };
    match done {
        Ok(paths) => paths.push(path.clone()),
        Err(e) => {
            report.errors.push(format!("{}: {e}", path.display()));
            report.failed.files.push(file.clone());
        }
    }
}

/// Files the app has since added to a store that is going away: they are part
/// of it, and would corrupt the store that comes back.
fn added_companions(record: &ImportRecord, backups: &Path) -> Vec<FileRef> {
    let mut known: HashSet<PathBuf> = record.files.iter().map(|f| f.path.clone()).collect();
    let mut added = Vec::new();
    for file in &record.files {
        let sqlite = backups::is_sqlite(&file.path)
            || matches!(&file.origin, FileOrigin::Replaced(b) if b.is_sqlite(backups));
        for path in backups::companions(&file.path, sqlite).unwrap_or_default() {
            // Beside a store this import never replaced, they are the user's.
            let ours = backups::anchor(&path).is_some_and(|a| record.wrote(&a));
            if ours && known.insert(path.clone()) {
                added.push(FileRef {
                    path,
                    seq: file.seq,
                    origin: FileOrigin::Created,
                    part: true,
                });
            }
        }
    }
    added
}

/// Undoes `record` under `dest_home`: removes the files it created, puts back
/// the ones it replaced (from `backups`), and removes the directories it
/// created (see below), its Keychain items and what it wrote into existing
/// stores (through `host` for the Keychain; everything else directly).
///
/// Created directories are removed deepest first, and only once empty: a
/// directory one import created may since hold another import's files, or
/// other apps' state (`~/Library/Application Support` on a fresh home), so
/// nothing the ledger does not name is ever deleted. Files an app wrote
/// after the import therefore keep their directory.
fn undo(
    record: &ImportRecord,
    backups: &Path,
    dest_home: &Path,
    host: &dyn HostEffects,
) -> WipeReport {
    let mut report = WipeReport::default();
    // Items in a store the import replaced as a whole go with it. Firefox's
    // also have entries in an undo log, which must see the store they are in.
    let replaced = |store: &Path| {
        let mut files = record.files.iter();
        files.any(|f| f.origin != FileOrigin::Created && f.path.starts_with(store))
    };
    let mut first = ImportRecord::default();
    let mut last = ImportRecord::default();
    for item in record.clone().take_items() {
        match (replaced(&item.store()), &item) {
            (false, _) => last.add_item(item),
            (true, ItemRef::Firefox(_)) => first.add_item(item),
            (true, _) => {}
        }
    }
    wipe_firefox_items(&first, dest_home, &mut report);
    // Deletions first: a file set aside comes back beside the others only
    // once those of the other generation are gone.
    let (created, kept): (Vec<_>, Vec<_>) = record
        .files
        .iter()
        .partition(|f| f.origin == FileOrigin::Created);
    for file in created.into_iter().chain(kept) {
        wipe_file(file, backups, dest_home, &mut report);
    }
    for item in &record.beneath {
        let store = item.store();
        if report
            .failed
            .files
            .iter()
            .any(|f| f.path.starts_with(&store))
        {
            report.failed.beneath.push(item.clone());
        } else {
            last.add_item(item.clone());
        }
    }
    wipe_items(&last, dest_home, &mut report);
    wipe_directories(&record.created_dirs, dest_home, &mut report);
    for item in &record.keychain_items {
        match crate::keychain::remove_generic(host, &item.service, &item.account) {
            Ok(true) => report.keychain_items_removed += 1,
            Ok(false) => {}
            Err(e) => {
                report
                    .errors
                    .push(format!("keychain item {:?}: {e}", item.service));
                report
                    .failed
                    .keychain_installed(&item.service, &item.account);
            }
        }
    }
    report
}

/// Takes merged items out of stores that stay.
fn wipe_items(ledger: &ImportRecord, dest_home: &Path, report: &mut WipeReport) {
    for row in &ledger.cookie_rows {
        // A missing database has no row to delete.
        match access(report, &row.db, dest_home, false, "a Cookies database") {
            Access::Present => {
                match undo_cookie_row(row) {
                    // Counts rows actually deleted: a second wipe removes nothing.
                    Ok(n) => report.cookie_rows_removed += n as u32,
                    Err(e) => {
                        report.errors.push(format!("{}: {e}", row.db.display()));
                        report.failed.cookie_rows.push(row.clone());
                    }
                }
            }
            Access::Failed => report.failed.cookie_rows.push(row.clone()),
            Access::Missing | Access::Refused => {}
        }
    }
    for row in &ledger.login_rows {
        match access(report, &row.db, dest_home, false, "a Login Data database") {
            Access::Present => match undo_login_row(row) {
                Ok(n) => report.login_rows_removed += n as u32,
                Err(e) => {
                    report.errors.push(format!("{}: {e}", row.db.display()));
                    report.failed.login_rows.push(row.clone());
                }
            },
            Access::Failed => report.failed.login_rows.push(row.clone()),
            Access::Missing | Access::Refused => {}
        }
    }
    for r in &ledger.local_storage {
        match access(report, &r.db, dest_home, true, "a LevelDB directory") {
            Access::Present => match undo_storage_keys(r) {
                Ok(n) => report.local_storage_keys_removed += n as u32,
                Err(e) => {
                    report.errors.push(format!("{}: {e}", r.db.display()));
                    report.failed.local_storage.push(r.clone());
                }
            },
            Access::Failed => report.failed.local_storage.push(r.clone()),
            Access::Missing | Access::Refused => {}
        }
    }
    wipe_firefox_items(ledger, dest_home, report);
}

/// Removes the directories an import created that are empty by now.
fn wipe_directories(created: &[PathBuf], dest_home: &Path, report: &mut WipeReport) {
    let mut dirs: Vec<&PathBuf> = created.iter().collect();
    dirs.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    for path in dirs {
        match access(report, path, dest_home, true, "a directory") {
            Access::Present => match std::fs::remove_dir(path) {
                Ok(()) => report.removed_paths.push(path.clone()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                // Not empty. Kept for the retry when it still holds an entry
                // that failed; otherwise it holds something the ledger does
                // not name, and is not retried.
                Err(_) if std::fs::read_dir(path).is_ok_and(|mut d| d.next().is_some()) => {
                    if report.failed.holds_under(path) {
                        report.failed.created_dirs.push(path.clone());
                    }
                }
                Err(e) => {
                    report.errors.push(format!("{}: {e}", path.display()));
                    report.failed.created_dirs.push(path.clone());
                }
            },
            Access::Failed => report.failed.created_dirs.push(path.clone()),
            Access::Missing | Access::Refused => {}
        }
    }
}

/// The outcome of wiping one ledger in a store.
#[derive(Debug)]
pub struct Wiped {
    /// Import id.
    pub import_id: String,
    /// What was done.
    pub report: WipeReport,
}

impl LedgerStore {
    /// The record for a new delivery into `home`. The caller holds
    /// [`Self::lock`] until the delivery is committed or rolled back.
    pub(crate) fn begin(
        &self,
        home: &Path,
        import_id: &str,
        provider: &str,
    ) -> io::Result<ImportRecord> {
        self.ensure_root()?;
        let backups = self.backups();
        create_private_dir_all(&backups)?;
        let known = self.list().0;
        let used = known
            .iter()
            .flat_map(|l| l.files.iter().map(|f| f.seq).chain([l.seq]))
            .chain(backups::deliveries(&backups)?)
            .max()
            .unwrap_or(0);
        // The clock keeps it above a ledger that cannot be read, too.
        let seq = now_ms().max(used + 1);
        Ok(ImportRecord {
            seq,
            vault: Some(Vault {
                ledgers: self.root.clone(),
                backups,
                home: home.to_path_buf(),
                seq,
                import_id: import_id.to_owned(),
                provider: provider.to_owned(),
                kept: 0,
            }),
            ..ImportRecord::default()
        })
    }

    /// Every other import's ledger.
    fn others(&self, import_id: &str) -> Vec<Ledger> {
        let mut ledgers = self.list().0;
        ledgers.retain(|l| l.import_id != import_id);
        ledgers
    }

    fn write_changed(&self, pool: &Pool) -> io::Result<()> {
        pool.changed
            .iter()
            .try_for_each(|at| self.write(&pool.ledgers[*at]))
    }

    /// Ledgers a finished import. What an earlier import under the same id
    /// left is merged into it.
    pub(crate) fn commit(
        &self,
        record: &ImportRecord,
        import_id: &str,
        provider: &str,
        expires_at_ms: u64,
    ) -> io::Result<()> {
        let mut ledger = Ledger::new(import_id, provider, record, expires_at_ms, now_ms());
        if let Some(earlier) = self.read(import_id)? {
            let mut earlier = earlier.record();
            let mut ledgers = self.others(import_id);
            ledgers.push(ledger);
            let mut pool = Pool::new(ledgers);
            pool.hand_over(&mut earlier);
            pool.changed.remove(&(pool.ledgers.len() - 1));
            self.write_changed(&pool)?;
            ledger = pool.ledgers.remove(pool.ledgers.len() - 1);
            let mut merged = ledger.record();
            merged.merge(earlier);
            ledger = Ledger::new(import_id, provider, &merged, expires_at_ms, now_ms());
        }
        self.write(&ledger)?;
        self.finish(record.seq);
        Ok(())
    }

    /// Undoes an import that is not ledgered. What could not be undone is
    /// ledgered on its own, for the next sweep.
    pub(crate) fn roll_back(
        &self,
        provider: &str,
        record: &ImportRecord,
        dest_home: &Path,
        host: &dyn HostEffects,
    ) -> io::Result<WipeReport> {
        let id = format!("unfinished-{}", record.seq);
        let ledger = Ledger::new(&id, provider, record, 1, now_ms());
        let report = self.undo_ledger(&ledger, dest_home, host)?;
        self.finish(record.seq);
        Ok(report)
    }

    /// The journal of delivery `seq` has done its work. A journal that stays
    /// behind is dealt with by [`Self::recover`].
    fn finish(&self, seq: u64) {
        let _ = std::fs::remove_file(backups::journal_path(&self.backups(), seq));
        self.drop_unneeded_backups();
    }

    /// Deletes kept files no ledger names. Does nothing while a ledger cannot
    /// be read: it may name any of them.
    fn drop_unneeded_backups(&self) {
        let (ledgers, unreadable) = self.list();
        if !unreadable.is_empty() {
            return;
        }
        let needed: HashSet<&Path> = ledgers
            .iter()
            .flat_map(|l| &l.files)
            .filter_map(|f| match &f.origin {
                FileOrigin::Replaced(backup) => Some(backup.file.as_path()),
                FileOrigin::Created => None,
            })
            .collect();
        let backups = self.backups();
        for seq in backups::deliveries(&backups).unwrap_or_default() {
            // What fails is tried again after the next change.
            let _ = backups::drop_unneeded(&backups, seq, |f| needed.contains(f));
        }
    }

    /// Undoes imports that were cut off (spacesd or the guest went down) before
    /// they were ledgered.
    pub(crate) fn recover(
        &self,
        dest_home: &Path,
        host: &dyn HostEffects,
    ) -> (Vec<Wiped>, Vec<UnreadableLedger>) {
        let backups = self.backups();
        let (mut wiped, mut unreadable) = (Vec::new(), Vec::new());
        let mut deliveries = backups::deliveries(&backups).unwrap_or_default();
        // Newest first: each puts back what the one before it wrote.
        deliveries.reverse();
        for seq in deliveries {
            match self.recover_one(seq, dest_home, host) {
                Ok(done) => wiped.extend(done),
                Err(e) => unreadable.push(UnreadableLedger {
                    path: backups::journal_path(&backups, seq),
                    error: e.to_string(),
                }),
            }
        }
        (wiped, unreadable)
    }

    fn recover_one(
        &self,
        seq: u64,
        dest_home: &Path,
        host: &dyn HostEffects,
    ) -> io::Result<Option<Wiped>> {
        let Some(lines) = backups::read_journal(&self.backups(), seq)? else {
            return Ok(None);
        };
        let mut record = ImportRecord {
            seq,
            ..ImportRecord::default()
        };
        let mut begin = None;
        for line in lines {
            match line {
                JournalLine::Begin {
                    import_id,
                    provider,
                } => begin = Some((import_id, provider)),
                JournalLine::File(file) => record.files.push(file),
                JournalLine::Directory(dir) => record.created_dirs.push(dir),
                JournalLine::Item(item) => record.add_item(item),
                JournalLine::Keychain(item) => {
                    record.keychain_installed(&item.service, &item.account)
                }
            }
        }
        let Some((import_id, provider)) = begin else {
            // Cut off in its first line: nothing had changed yet.
            self.finish(seq);
            return Ok(None);
        };
        if self.read(&import_id)?.is_some_and(|l| l.seq == seq) {
            // Ledgered; only the journal was left.
            self.finish(seq);
            return Ok(None);
        }
        record.find_leftovers()?;
        let report = self.roll_back(&provider, &record, dest_home, host)?;
        Ok(Some(Wiped { import_id, report }))
    }

    /// Undoes `ledger` and then removes it, or, when some entries failed,
    /// rewrites it with just those so a later sweep retries. Ledgers it hands
    /// anything to are on disk before a file is touched.
    fn undo_ledger(
        &self,
        ledger: &Ledger,
        dest_home: &Path,
        host: &dyn HostEffects,
    ) -> io::Result<WipeReport> {
        let mut record = ledger.record();
        let mut pool = Pool::new(self.others(&ledger.import_id));
        pool.hand_over(&mut record);
        pool.hand_over_shared_stores(&mut record, &ledger.provider);
        self.write_changed(&pool)?;
        let backups = self.backups();
        if !ledger.partly_wiped {
            record.files.extend(added_companions(&record, &backups));
        }
        let mut report = undo(&record, &backups, dest_home, host);
        let gone = || report.removed_paths.iter().chain(&report.restored_paths);
        pool.forget_items(ledger.seq, |store| gone().any(|p| holds_store(store, p)));
        self.write_changed(&pool)?;
        if report.complete() {
            self.remove(&ledger.import_id)?;
        } else {
            report.failed.seq = ledger.seq;
            // Already due, also when the wipe came before the expiry.
            let mut rest = Ledger::new(
                &ledger.import_id,
                &ledger.provider,
                &report.failed,
                1,
                ledger.imported_at_ms,
            );
            rest.partly_wiped = true;
            self.write(&rest)?;
        }
        Ok(report)
    }

    /// Wipes the import `import_id` and forgets its ledger, but for entries
    /// that failed. `Ok(None)` when there is no such import.
    pub fn wipe_and_forget(
        &self,
        import_id: &str,
        dest_home: &Path,
        host: &dyn HostEffects,
    ) -> io::Result<Option<WipeReport>> {
        let _changes = self.lock();
        let (_, unreadable) = self.recover(dest_home, host);
        if let Some(first) = unreadable.first() {
            return Err(io::Error::other(format!(
                "unfinished import {}: {}",
                first.path.display(),
                first.error
            )));
        }
        let Some(ledger) = self.read(import_id)? else {
            return Ok(None);
        };
        let report = self.undo_ledger(&ledger, dest_home, host)?;
        self.drop_unneeded_backups();
        Ok(Some(report))
    }

    /// Wipes every readable ledger that expired at `now_ms`, and undoes imports
    /// that were cut off. Unreadable ledgers are returned untouched for the
    /// caller to log; they are never dropped.
    pub fn sweep_expired(
        &self,
        now_ms: u64,
        dest_home: &Path,
        host: &dyn HostEffects,
    ) -> (Vec<Wiped>, Vec<UnreadableLedger>) {
        let _changes = self.lock();
        let (mut wiped, mut unreadable) = self.recover(dest_home, host);
        let (ledgers, bad) = self.list();
        unreadable.extend(bad);
        let expired = ledgers.into_iter().filter(|l| l.expired(now_ms));
        for import_id in expired.map(|l| l.import_id) {
            // Read again: the wipe before this one may have changed it.
            let undone = self.read(&import_id).and_then(|ledger| {
                ledger
                    .map(|l| self.undo_ledger(&l, dest_home, host))
                    .transpose()
            });
            match undone {
                Ok(Some(report)) => wiped.push(Wiped { import_id, report }),
                Ok(None) => {}
                Err(e) => unreadable.push(UnreadableLedger {
                    path: self.path_for(&import_id),
                    error: e.to_string(),
                }),
            }
        }
        if !wiped.is_empty() {
            self.drop_unneeded_backups();
        }
        (wiped, unreadable)
    }
}

/// Wipes a ledger that is in no store.
#[cfg(test)]
pub(crate) fn wipe(ledger: &Ledger, dest_home: &Path, host: &dyn HostEffects) -> WipeReport {
    undo(&ledger.record(), Path::new("no-backups"), dest_home, host)
}

/// Unix time now, in milliseconds.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Makes sure there is a file at `path` for a database, created 0600 when it is
/// missing. SQLite would create it readable by everyone, and whoever opened it
/// before its permissions changed could read all that is written to it later.
/// SQLite's journals take their permissions from it.
pub(crate) fn ensure_private_db(path: &Path) -> io::Result<()> {
    match create_new_private(path) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
        _ => Ok(()),
    }
}

/// Creates `path` with `O_EXCL` and mode 0600.
pub fn create_new_private(path: &Path) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Replaces `path` atomically with a 0600 file that keeps the old one's owner.
/// Each call has its own temp file, so threads can write the same `path`.
pub(crate) fn write_private_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    #[cfg(test)]
    if BLOCKED_WRITE.with_borrow(|blocked| blocked.as_deref() == Some(path)) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "test blocked write",
        ));
    }
    replace_with(path, true, |file| {
        file.write_all(bytes)?;
        keep_owner(path, file)
    })
}

/// Starts the extension of the temp files of [`replace_with`]; the process id,
/// a dash and a counter follow.
const TEMP_EXTENSION: &str = "tmp-";

/// What a temp file name of [`replace_with`] has before its two numbers. None
/// for any other name.
fn temp_prefix(name: &OsStr) -> Option<&OsStr> {
    let name = name.to_str()?;
    let digits = |c: char| c.is_ascii_digit();
    let rest = name.trim_end_matches(digits);
    let prefix = rest.strip_suffix('-')?.trim_end_matches(digits);
    let numbered = rest.len() < name.len() && prefix.len() + 1 < rest.len();
    (numbered && prefix.ends_with(TEMP_EXTENSION)).then(|| OsStr::new(prefix))
}

/// Replaces `path` atomically with a new 0600 file that `fill` writes, created
/// with `O_EXCL` beside it. A symlink at `path` is replaced, not followed.
/// `durable` waits until the new file is on disk.
pub(crate) fn replace_with(
    path: &Path,
    durable: bool,
    fill: impl FnOnce(&mut std::fs::File) -> io::Result<()>,
) -> io::Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("{TEMP_EXTENSION}{}-{seq}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut file = create_new_private(&tmp)?;
    let written = fill(&mut file).and_then(|()| if durable { file.sync_all() } else { Ok(()) });
    drop(file);
    if let Err(e) = written.and_then(|()| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if durable {
        if let Some(dir) = path.parent() {
            sync_dir(dir);
        }
    }
    Ok(())
}

/// Makes renames and new files in `dir` durable, where directories can be
/// synced.
pub(crate) fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    let _ = std::fs::File::open(dir).and_then(|d| d.sync_all());
    #[cfg(not(unix))]
    let _ = dir;
}

#[cfg(test)]
thread_local! {
    /// The path [`write_private_atomic`] refuses to write on this thread.
    static BLOCKED_WRITE: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Makes [`write_private_atomic`] fail for `path` on this thread, and only
/// there, until the guard drops. Reads are not affected.
#[cfg(test)]
pub(crate) fn block_private_write(path: &Path) -> BlockedWriteGuard {
    BlockedWriteGuard {
        previous: BLOCKED_WRITE.replace(Some(path.to_path_buf())),
        _this_thread: std::marker::PhantomData,
    }
}

/// Puts back what [`block_private_write`] replaced, also when a test panics.
#[cfg(test)]
#[must_use = "the write is only blocked while the guard lives"]
pub(crate) struct BlockedWriteGuard {
    previous: Option<PathBuf>,
    /// Not `Send`: it must drop on the thread whose state it restores.
    _this_thread: std::marker::PhantomData<*const ()>,
}

#[cfg(test)]
impl Drop for BlockedWriteGuard {
    fn drop(&mut self) {
        BLOCKED_WRITE.set(self.previous.take());
    }
}

/// Gives `new` the owner of the file at `path`, if there is one: a service
/// running as root must not take a user's file away from them.
fn keep_owner(path: &Path, new: &std::fs::File) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let old = match std::fs::symlink_metadata(path) {
            Ok(old) => old,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        if old.uid() != new.metadata()?.uid() {
            std::os::unix::fs::fchown(new, Some(old.uid()), Some(old.gid()))?;
        }
    }
    #[cfg(not(unix))]
    let _ = (path, new);
    Ok(())
}

/// `create_dir_all` whose new directories are 0700, and `dir` itself set to
/// 0700 even if it existed.
pub fn create_private_dir_all(dir: &Path) -> io::Result<()> {
    dir_builder(0o700).create(dir)?;
    set_mode(dir, 0o700)
}

/// Creates a directory and its missing parents with permission bits `mode`
/// (Unix), less the umask.
fn dir_builder(mode: u32) -> std::fs::DirBuilder {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    builder
}

fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::FakeHost;

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn created(path: &Path) -> FileRef {
        FileRef {
            path: path.to_path_buf(),
            seq: 0,
            origin: FileOrigin::Created,
            part: false,
        }
    }

    fn ledger(id: &str, files: &[PathBuf], dirs: &[PathBuf], expires: u64) -> Ledger {
        Ledger {
            version: LEDGER_VERSION,
            import_id: id.into(),
            provider: "chrome".into(),
            seq: 0,
            files: files.iter().map(|p| created(p)).collect(),
            directories: dirs.to_vec(),
            keychain_items: vec![],
            cookie_rows: vec![],
            local_storage: vec![],
            login_rows: vec![],
            firefox_items: vec![],
            beneath: vec![],
            partly_wiped: false,
            expires_at_ms: expires,
            imported_at_ms: 1,
        }
    }

    #[test]
    fn record_notes_only_directories_it_created() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".config")).unwrap();
        let mut record = ImportRecord::default();
        record
            .create_dir_all(&home.path().join(".config/app/Default"))
            .unwrap();
        record.create_dir_all(&home.path().join(".config")).unwrap();
        assert_eq!(
            record.created_dirs,
            vec![
                home.path().join(".config/app"),
                home.path().join(".config/app/Default")
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn store_is_private_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let store = LedgerStore::new(dir.path().join("ledger"));
        let l = ledger("imp/../weird id", &[dir.path().join("a")], &[], 5);
        store.write(&l).unwrap();
        assert_eq!(mode(store.root()), 0o700);
        let path = store.path_for(&l.import_id);
        assert_eq!(path.parent().unwrap(), store.root());
        assert_eq!(mode(&path), 0o600);
        assert_eq!(store.read(&l.import_id).unwrap(), Some(l.clone()));
        assert_eq!(store.read("other").unwrap(), None);
        let (all, bad) = store.list();
        assert_eq!(all, vec![l.clone()]);
        assert!(bad.is_empty());
        store.remove(&l.import_id).unwrap();
        assert!(store.list().0.is_empty());
    }

    #[test]
    fn threads_can_replace_the_same_file_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.json");
        std::thread::scope(|scope| {
            for n in 0..8u8 {
                let path = &path;
                scope.spawn(move || {
                    for _ in 0..20 {
                        write_private_atomic(path, &[n; 4096]).unwrap();
                    }
                });
            }
        });
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes, vec![bytes[0]; 4096], "one whole write");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_that_failed_keeps_its_parents_for_the_retry() {
        let home = tempfile::tempdir().unwrap();
        let (outer, inner) = (home.path().join("a"), home.path().join("a/b"));
        std::fs::create_dir_all(&inner).unwrap();
        let store = LedgerStore::new(home.path().join("ledgers"));
        // rmdir refuses a path that ends in ".", for root too.
        let l = ledger("i", &[], &[outer.clone(), inner.join(".")], 0);
        store.write(&l).unwrap();
        let report = store
            .wipe_and_forget("i", home.path(), &FakeHost::new())
            .unwrap()
            .unwrap();
        assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
        assert_eq!(report.failed.created_dirs, [inner.clone(), outer.clone()]);
        let rest = store.read("i").unwrap().unwrap();
        assert_eq!(rest.directories, [inner.clone(), outer.clone()]);
        std::fs::remove_dir(&inner).unwrap();
        let report = store
            .wipe_and_forget("i", home.path(), &FakeHost::new())
            .unwrap()
            .unwrap();
        assert!(report.complete(), "{:?}", report.errors);
        assert!(!outer.exists());
        assert!(store.read("i").unwrap().is_none());
    }

    /// A lookup that fails says nothing about whether the path is there.
    #[cfg(unix)]
    #[test]
    fn a_path_that_cannot_be_looked_at_stays_in_the_ledger() {
        let home = tempfile::tempdir().unwrap();
        // Longer than any file name may be: lstat fails, for root too.
        let long = "x".repeat(300);
        let path = home.path().join(&long);
        let mut l = ledger("i", &[path.join("f")], std::slice::from_ref(&path), 0);
        l.firefox_items.push(FirefoxItemRef {
            profile: home.path().to_path_buf(),
            store: Path::new("storage/default")
                .join(&long)
                .join("ls/data.sqlite"),
            key: "k".into(),
            write_id: "w".into(),
            digest: "d".into(),
        });
        std::fs::create_dir_all(home.path().join("storage/default")).unwrap();
        let report = wipe(&l, home.path(), &FakeHost::new());
        assert_eq!(report.errors.len(), 3, "{:?}", report.errors);
        assert!(report.refused.is_empty(), "{:?}", report.refused);
        assert_eq!(report.failed.files, l.files);
        assert_eq!(report.failed.created_dirs, l.directories);
        assert_eq!(report.failed.firefox_items, l.firefox_items);
    }

    #[test]
    fn wipe_removes_files_and_created_dirs_only() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        std::fs::create_dir_all(h.join(".config/other")).unwrap();
        std::fs::write(h.join(".config/other/keep"), b"k").unwrap();
        let mut record = ImportRecord::default();
        record
            .create_dir_all(&h.join(".config/app/Default"))
            .unwrap();
        std::fs::write(h.join(".config/app/Default/Cookies"), b"c").unwrap();
        record
            .file_created(&h.join(".config/app/Default/Cookies"))
            .unwrap();
        // Written by the app after the import, inside a created dir.
        std::fs::write(h.join(".config/app/Default/Cookies-journal"), b"j").unwrap();
        let l = Ledger::new("x", "chrome", &record, 0, 1);
        let report = wipe(&l, h, &FakeHost::new());
        assert!(report.refused.is_empty(), "{:?}", report.refused);
        assert!(report.complete());
        assert!(!h.join(".config/app/Default/Cookies").exists());
        // Unledgered content keeps its (created) directory.
        assert!(h.join(".config/app/Default/Cookies-journal").exists());
        assert!(h.join(".config/other/keep").exists());
        assert!(report
            .removed_paths
            .contains(&h.join(".config/app/Default/Cookies")));
        std::fs::remove_file(h.join(".config/app/Default/Cookies-journal")).unwrap();
        let report = wipe(&l, h, &FakeHost::new());
        assert_eq!(
            report.removed_paths,
            vec![h.join(".config/app/Default"), h.join(".config/app")]
        );
        assert!(h.join(".config/other/keep").exists());
    }

    /// A `Cookies` database the import did not create: `wipe` must `DELETE`
    /// only the rows it ledgered, never the database file (not in
    /// `removed_paths`) and never a row some other session (pre-existing,
    /// or another import) left in the same table.
    #[test]
    fn wipe_deletes_only_its_own_cookie_rows_never_the_database_or_other_rows() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        std::fs::create_dir_all(h.join(".config/app/Default")).unwrap();
        let db = h.join(".config/app/Default/Cookies");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE cookies (
                host_key TEXT NOT NULL,
                name TEXT NOT NULL,
                value TEXT NOT NULL,
                path TEXT NOT NULL,
                UNIQUE (host_key, name, path)
            );",
        )
        .unwrap();
        // A row that predates this import, at the destination's own site.
        conn.execute(
            "INSERT INTO cookies (host_key, name, value, path) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params!["example.test", "pre_existing", "keep-me", "/"],
        )
        .unwrap();
        // The row this import wrote.
        conn.execute(
            "INSERT INTO cookies (host_key, name, value, path) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![".github.com", "user_session", "teleported", "/"],
        )
        .unwrap();
        drop(conn);

        let mut record = ImportRecord::default();
        record
            .merging(vec![ItemRef::Cookie(CookieRowRef {
                db: db.clone(),
                host_key: ".github.com".into(),
                name: "user_session".into(),
                path: "/".into(),
                key: Vec::new(),
                prior: None,
            })])
            .unwrap();
        let l = Ledger::new("x", "chrome", &record, 0, 1);
        let report = wipe(&l, h, &FakeHost::new());
        assert!(report.refused.is_empty(), "{:?}", report.refused);
        assert!(report.complete(), "{:?}", report.errors);
        assert_eq!(report.cookie_rows_removed, 1);
        // The database file itself was never touched as a "removed path".
        assert!(db.is_file());
        assert!(!report.removed_paths.contains(&db));

        let conn = rusqlite::Connection::open(&db).unwrap();
        let mut stmt = conn
            .prepare("SELECT host_key, name FROM cookies ORDER BY host_key")
            .unwrap();
        let remaining: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            remaining,
            vec![("example.test".to_string(), "pre_existing".to_string())]
        );

        // Wiping again (the row already gone) is not an error.
        let report = wipe(&l, h, &FakeHost::new());
        assert!(report.complete(), "{:?}", report.errors);
        assert_eq!(report.cookie_rows_removed, 0);
    }

    #[test]
    fn created_dirs_are_removed_only_when_empty() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let mut record = ImportRecord::default();
        record.create_dir_all(&h.join(".claude")).unwrap();
        std::fs::write(h.join(".claude/.credentials.json"), b"c").unwrap();
        record
            .file_created(&h.join(".claude/.credentials.json"))
            .unwrap();
        std::fs::write(h.join(".claude/later.txt"), b"l").unwrap();
        let report = wipe(
            &Ledger::new("x", "claude-code", &record, 0, 1),
            h,
            &FakeHost::new(),
        );
        assert!(report.complete());
        assert!(!h.join(".claude/.credentials.json").exists());
        assert!(h.join(".claude/later.txt").exists());
        std::fs::remove_file(h.join(".claude/later.txt")).unwrap();
        let report = wipe(
            &Ledger::new("x", "claude-code", &record, 0, 1),
            h,
            &FakeHost::new(),
        );
        assert_eq!(report.removed_paths, vec![h.join(".claude")]);
    }

    #[test]
    fn traversal_and_outside_paths_are_refused() {
        let home = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join("victim");
        std::fs::write(&victim, b"v").unwrap();
        let h = home.path();
        let l = ledger(
            "x",
            &[
                victim.clone(),
                h.join("../")
                    .join(outside.path().file_name().unwrap())
                    .join("victim"),
                PathBuf::from("relative/file"),
                h.to_path_buf(),
            ],
            &[outside.path().to_path_buf(), h.to_path_buf()],
            0,
        );
        let report = wipe(&l, h, &FakeHost::new());
        assert_eq!(report.refused.len(), 6, "{:?}", report.refused);
        assert!(report.removed_paths.is_empty());
        assert!(victim.exists());
        assert!(h.exists());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_never_followed() {
        let home = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let h = home.path();
        std::fs::write(outside.path().join("victim"), b"v").unwrap();
        std::fs::create_dir(outside.path().join("dir")).unwrap();
        std::fs::write(outside.path().join("dir/inner"), b"i").unwrap();
        // A ledgered file that is now a symlink, a ledgered path under a
        // symlinked directory, and a ledgered directory that is a symlink.
        std::os::unix::fs::symlink(outside.path().join("victim"), h.join("link")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("dir"), h.join("dirlink")).unwrap();
        std::fs::create_dir(h.join("real")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("dir"), h.join("real/sub")).unwrap();
        let l = ledger(
            "x",
            &[h.join("link"), h.join("dirlink/inner")],
            &[h.join("real/sub"), h.join("dirlink")],
            0,
        );
        let report = wipe(&l, h, &FakeHost::new());
        assert_eq!(report.refused.len(), 4, "{:?}", report.refused);
        assert!(report.removed_paths.is_empty());
        assert!(outside.path().join("victim").exists());
        assert!(outside.path().join("dir/inner").exists());
        assert!(h.join("link").symlink_metadata().is_ok());
    }

    /// The Keyvault broker sends `expires_at_ms: 0` while auto-wipe is off:
    /// such an import never expires on its own, however late it is.
    #[test]
    fn a_zero_expiry_never_expires() {
        let forever = ledger("kv", &[], &[], 0);
        assert!(!forever.expired(0));
        assert!(!forever.expired(u64::MAX));
        let timed = ledger("kv", &[], &[], 5_000);
        assert!(!timed.expired(4_999));
        assert!(timed.expired(5_000));
    }

    #[test]
    fn sweep_wipes_expired_but_not_live_and_keeps_unreadable() {
        let home = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let h = home.path();
        let store = LedgerStore::new(state.path().join("ledger"));
        for name in ["old", "live", "forever"] {
            std::fs::write(h.join(name), b"x").unwrap();
        }
        store
            .write(&ledger("old", &[h.join("old")], &[], 1_000))
            .unwrap();
        store
            .write(&ledger("live", &[h.join("live")], &[], 5_000))
            .unwrap();
        store
            .write(&ledger("forever", &[h.join("forever")], &[], 0))
            .unwrap();
        let garbage = store.root().join("garbage.json");
        std::fs::write(&garbage, b"{not json").unwrap();
        let (wiped, unreadable) = store.sweep_expired(2_000, h, &FakeHost::new());
        assert_eq!(wiped.len(), 1);
        assert_eq!(wiped[0].import_id, "old");
        assert_eq!(unreadable.len(), 1);
        assert_eq!(unreadable[0].path, garbage);
        assert!(garbage.exists(), "an unreadable ledger is never dropped");
        assert!(!h.join("old").exists());
        assert!(h.join("live").exists() && h.join("forever").exists());
        assert!(store.read("old").unwrap().is_none());
        assert!(store.read("live").unwrap().is_some());
    }
    /// spacesd or the guest went down half way through an import: the journal
    /// is enough to put everything back.
    #[test]
    fn an_import_that_was_cut_off_is_undone_by_the_next_sweep() {
        let home = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let h = home.path();
        let file = h.join("config");
        std::fs::write(&file, b"mine").unwrap();
        let cut_off = |store: &LedgerStore| {
            let mut record = store.begin(h, "i", "chrome").unwrap();
            record.write_file(&file, 0o600, b"theirs").unwrap();
            record
                .write_file(&h.join("new/file"), 0o600, b"new")
                .unwrap();
            record
        };
        let store = LedgerStore::new(state.path().join("ledger"));
        let record = cut_off(&store);
        // The last line was cut off too.
        let journal = backups::journal_path(&store.backups(), record.seq);
        let mut out = std::fs::File::options()
            .append(true)
            .open(&journal)
            .unwrap();
        out.write_all(b"{\"file\":{\"pa").unwrap();
        drop(out);

        let store = LedgerStore::new(store.root());
        let (wiped, unreadable) = store.sweep_expired(0, h, &FakeHost::new());
        assert!(unreadable.is_empty(), "{unreadable:?}");
        assert_eq!(wiped.len(), 1);
        assert_eq!(wiped[0].import_id, "i");
        assert_eq!(std::fs::read(&file).unwrap(), b"mine");
        assert!(!h.join("new").exists());
        assert_eq!(std::fs::read_dir(store.backups()).unwrap().count(), 0);

        // Cut off just after it was ledgered: nothing to undo.
        let record = cut_off(&store);
        store
            .write(&Ledger::new("i", "chrome", &record, 0, 1))
            .unwrap();
        let (wiped, _) = store.sweep_expired(0, h, &FakeHost::new());
        assert!(wiped.is_empty());
        assert_eq!(std::fs::read(&file).unwrap(), b"theirs");
        store.wipe_and_forget("i", h, &FakeHost::new()).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"mine");
    }

    /// Cut off inside the write itself: the temp file holds the session.
    #[test]
    fn a_half_written_file_of_an_import_that_was_cut_off_is_removed() {
        let home = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let h = home.path();
        let store = LedgerStore::new(state.path().join("ledger"));
        let mut record = store.begin(h, "i", "slack").unwrap();
        let file = h.join("app/auth.json");
        record.write_file(&file, 0o600, b"token").unwrap();
        drop(record);
        std::fs::rename(&file, h.join("app/auth.tmp-4242-7")).unwrap();
        // Not named like one of ours.
        let others = ["auth.tmp-7", "auth.tmp-a-7", "other.tmp-4242-7"];
        for name in others {
            std::fs::write(h.join("app").join(name), b"mine").unwrap();
        }

        let (wiped, unreadable) = store.sweep_expired(0, h, &FakeHost::new());
        assert!(unreadable.is_empty(), "{unreadable:?}");
        assert_eq!(wiped.len(), 1);
        assert!(!h.join("app/auth.tmp-4242-7").exists());
        for name in others {
            assert!(h.join("app").join(name).exists(), "{name}");
        }
    }

    #[test]
    fn only_temp_names_have_a_temp_prefix() {
        let prefix = |name: &str| temp_prefix(OsStr::new(name)).map(|p| p.to_owned());
        assert_eq!(prefix("auth.tmp-12-3"), Some("auth.tmp-".into()));
        for name in [
            "auth.json",
            "auth.tmp-",
            "auth.tmp-12",
            "auth.tmp-12-",
            "12-3",
            "a-12-3",
        ] {
            assert_eq!(prefix(name), None, "{name}");
        }
    }

    /// Cut off after its cookies were committed: they are the session itself,
    /// and no ledger names them.
    #[test]
    fn cookies_of_an_import_that_was_cut_off_are_undone() {
        let home = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let profile = home.path().join("Default");
        let store = LedgerStore::new(state.path().join("ledger"));
        let mut record = store.begin(home.path(), "i", "chrome").unwrap();
        let cookie = cua_teleport_bundle::cookies::CookieItem {
            host_key: ".github.com".into(),
            name: "user_session".into(),
            value: b"secret".to_vec(),
            path: "/".into(),
            expires_utc: 0,
            is_secure: true,
            is_httponly: true,
            samesite: 1,
            extra: Default::default(),
        };
        crate::cookies::install_cookies(
            &FakeHost::new(),
            &profile,
            "Chrome Safe Storage",
            cua_teleport_bundle::Platform::Linux,
            &[cookie],
            &mut record,
        )
        .unwrap();
        drop(record);

        store.sweep_expired(0, home.path(), &FakeHost::new());
        for db in ["Network/Cookies", "Cookies"] {
            let conn = rusqlite::Connection::open(profile.join(db)).unwrap();
            let left: i64 = conn
                .query_row("SELECT count(*) FROM cookies", [], |r| r.get(0))
                .unwrap();
            assert_eq!(left, 0, "{db}");
        }
    }

    /// The item is named before it is installed, so it goes too.
    #[test]
    fn a_keychain_item_of_an_import_that_was_cut_off_is_undone() {
        let home = tempfile::tempdir().unwrap();
        let store = LedgerStore::new(home.path().join("ledger"));
        let record = store.begin(home.path(), "i", "slack").unwrap();
        record.installing_keychain("svc", "acct").unwrap();
        let lines = backups::read_journal(&store.backups(), record.seq);
        let lines = lines.unwrap().unwrap();
        assert!(
            matches!(&lines[..], [JournalLine::Begin { .. }, JournalLine::Keychain(k)]
                if k.service == "svc" && k.account == "acct"),
            "{lines:?}"
        );
        let (wiped, unreadable) = store.sweep_expired(0, home.path(), &FakeHost::new());
        assert!(unreadable.is_empty(), "{unreadable:?}");
        assert_eq!(wiped.len(), 1);
    }

    /// A crashed delivery over an active one must be recovered before wiping
    /// the active delivery so a later sweep cannot resurrect it over the user.
    #[test]
    fn wipe_recovers_crashed_delivery_before_wiping_earlier_one() {
        let home = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let h = home.path();
        let host = FakeHost::new();
        let file = h.join("config");
        std::fs::write(&file, b"mine").unwrap();
        let store = LedgerStore::new(state.path().join("ledger"));

        let mut b = store.begin(h, "b", "chrome").unwrap();
        b.write_file(&file, 0o600, b"b").unwrap();
        store.commit(&b, "b", "chrome", 0).unwrap();

        // Delivery "a" overwrites "b" and crashes before committing its ledger.
        let mut a = store.begin(h, "a", "chrome").unwrap();
        a.write_file(&file, 0o600, b"a").unwrap();
        assert!(backups::journal_path(&store.backups(), a.seq).exists());
        drop(a);

        let store = LedgerStore::new(store.root());
        let report = store.wipe_and_forget("b", h, &host).unwrap().unwrap();
        assert!(report.complete(), "{report:?}");
        assert_eq!(std::fs::read(&file).unwrap(), b"mine");

        let (wiped, unreadable) = store.sweep_expired(0, h, &host);
        assert!(wiped.is_empty(), "{wiped:?}");
        assert!(unreadable.is_empty(), "{unreadable:?}");
        assert_eq!(std::fs::read(&file).unwrap(), b"mine");
        assert!(store.list().0.is_empty());
        assert_eq!(std::fs::read_dir(store.backups()).unwrap().count(), 0);
    }

    /// A committed delivery whose journal was left behind must have that
    /// journal retired before wiping, so a later sweep cannot overwrite later
    /// edits made by the user.
    #[test]
    fn wipe_recovers_leftover_journal_of_committed_delivery() {
        let home = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let h = home.path();
        let host = FakeHost::new();
        let file = h.join("config");
        std::fs::write(&file, b"mine").unwrap();
        let store = LedgerStore::new(state.path().join("ledger"));

        let mut a = store.begin(h, "a", "chrome").unwrap();
        a.write_file(&file, 0o600, b"a").unwrap();
        // Write the ledger without removing the journal (crash post-commit).
        store.write(&Ledger::new("a", "chrome", &a, 0, 1)).unwrap();
        assert!(backups::journal_path(&store.backups(), a.seq).exists());

        let store = LedgerStore::new(store.root());
        let report = store.wipe_and_forget("a", h, &host).unwrap().unwrap();
        assert!(report.complete(), "{report:?}");
        assert_eq!(std::fs::read(&file).unwrap(), b"mine");

        std::fs::write(&file, b"edited").unwrap();
        let (wiped, unreadable) = store.sweep_expired(0, h, &host);
        assert!(wiped.is_empty(), "{wiped:?}");
        assert!(unreadable.is_empty(), "{unreadable:?}");
        assert_eq!(std::fs::read(&file).unwrap(), b"edited");
        assert!(store.list().0.is_empty());
        assert_eq!(std::fs::read_dir(store.backups()).unwrap().count(), 0);
    }

    /// If an unfinished journal cannot be recovered, wiping fails closed
    /// instead of removing an earlier ledger out from under it.
    #[test]
    fn wipe_refuses_to_proceed_when_recovery_fails() {
        let home = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let h = home.path();
        let host = FakeHost::new();
        let file = h.join("config");
        std::fs::write(&file, b"mine").unwrap();
        let store = LedgerStore::new(state.path().join("ledger"));

        let mut b = store.begin(h, "b", "chrome").unwrap();
        b.write_file(&file, 0o600, b"b").unwrap();
        store.commit(&b, "b", "chrome", 0).unwrap();

        let corrupt_seq = b.seq + 1;
        let journal = backups::journal_path(&store.backups(), corrupt_seq);
        std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
        std::fs::write(&journal, b"{not json\n").unwrap();

        store.wipe_and_forget("b", h, &host).unwrap_err();
        assert!(store.read("b").unwrap().is_some());
        assert_eq!(std::fs::read(&file).unwrap(), b"b");
    }

    /// An import that cannot be ledgered is undone, and a wipe that is cut off
    /// between two ledgers can be repeated.
    #[test]
    fn a_ledger_that_cannot_be_written_changes_nothing() {
        let home = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let h = home.path();
        let host = FakeHost::new();
        let file = h.join("config");
        std::fs::write(&file, b"mine").unwrap();
        let store = LedgerStore::new(state.path().join("ledger"));
        let deliver = |id: &str| {
            let mut record = store.begin(h, id, "chrome").unwrap();
            record.write_file(&file, 0o600, id.as_bytes()).unwrap();
            let committed = store.commit(&record, id, "chrome", 0);
            if committed.is_err() {
                let undone = store.roll_back("chrome", &record, h, &host).unwrap();
                assert!(undone.complete(), "{undone:?}");
            }
            committed
        };
        deliver("a").unwrap();
        {
            let _blocked = block_private_write(&store.path_for("b"));
            deliver("b").unwrap_err();
        }
        assert_eq!(std::fs::read(&file).unwrap(), b"a");
        deliver("b").unwrap();
        {
            let _blocked = block_private_write(&store.path_for("b"));
            store.wipe_and_forget("a", h, &host).unwrap_err();
        }
        assert_eq!(std::fs::read(&file).unwrap(), b"b");
        // As if it stopped after `b` was rewritten and before `a` was removed.
        let a = store.read("a").unwrap().unwrap();
        store.wipe_and_forget("a", h, &host).unwrap();
        store.write(&a).unwrap();
        store.wipe_and_forget("a", h, &host).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"b");
        store.wipe_and_forget("b", h, &host).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"mine");
        assert_eq!(std::fs::read_dir(store.backups()).unwrap().count(), 0);
    }

    #[test]
    fn a_bundle_cannot_write_outside_the_home_or_into_the_ledger() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let store = LedgerStore::new(h.join("state/ledger"));
        let mut record = store.begin(h, "i", "chrome").unwrap();
        for path in [
            h.join("../escaped"),
            store.path_for("other"),
            store.backups().join("1/0"),
        ] {
            let error = record.write_file(&path, 0o600, b"x").unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
        }
        assert!(record.is_empty());
    }

    /// Without a store there is nowhere to keep a file, so none is replaced.
    #[test]
    fn a_record_without_a_store_never_replaces_a_file() {
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("f");
        std::fs::write(&file, b"mine").unwrap();
        let mut record = ImportRecord::default();
        record.write_file(&file, 0o600, b"theirs").unwrap_err();
        assert_eq!(std::fs::read(&file).unwrap(), b"mine");
    }
}
