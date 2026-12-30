// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Where the app's webviews keep data: under the app's data directory
//! (`$HOME/Library/Application Support/com.trycua.spaces.prototype` on
//! macOS), never the platform's per-user default.
//!
//! WKWebView cannot be pointed at a directory and ignores `HOME`: with its
//! default store, web storage lands in the real `~/Library/WebKit/<app>`.
//! So every window is built through [`isolate`]: a data directory under the
//! app's data directory on Windows and Linux, a non-persistent store on
//! macOS. The page's small settings (`localStorage` keys in
//! `src/state/settings.ts`) live in [`UiStorage`] instead: injected before
//! the page runs as `window.__CUA_UI_STORAGE__` and written back through
//! [`ui_storage_set`], which also updates every open window.

use std::collections::BTreeMap;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use tauri::{Manager, Runtime};

/// The file, in the app's data directory.
pub const UI_STORAGE_FILE: &str = "ui-storage.json";
/// The page reads the injected values from this global.
pub const UI_STORAGE_GLOBAL: &str = "__CUA_UI_STORAGE__";

/// Keys are the page's (`cua.settings.menuBar`, ...).
fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

type Values = BTreeMap<String, String>;

/// `bytes` in a new, synced, owner-only (0600 on Unix) temporary file in
/// `dir`, ready to be renamed into place.
fn temp_file(dir: &Path, bytes: &[u8]) -> io::Result<tempfile::NamedTempFile> {
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    Ok(tmp)
}

/// Makes a rename in `dir` durable, where the platform can.
fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Err(e) = std::fs::File::open(dir).and_then(|d| d.sync_all()) {
        eprintln!("[cua-spaces] could not sync {}: {e}", dir.display());
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// The directory of the storage file.
fn parent(path: &Path) -> io::Result<&Path> {
    path.parent()
        .ok_or_else(|| io::Error::other("the UI storage file has no directory"))
}

/// Replaces `path` with `bytes`: after a crash it holds the old or the new
/// content, never a part.
fn write_atomically(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = parent(path)?;
    std::fs::create_dir_all(dir)?;
    temp_file(dir, bytes)?.persist(path)?;
    sync_dir(dir);
    Ok(())
}

/// Moves a damaged file's `bytes` to a new `<file>.corrupt-<stamp>` next to
/// it, never over an earlier backup, and returns the backup's path.
fn set_aside(path: &Path, bytes: &[u8], stamp: u128) -> io::Result<PathBuf> {
    let dir = parent(path)?;
    let mut tmp = temp_file(dir, bytes)?;
    let mut n = 0u32;
    let backup = loop {
        let suffix = if n == 0 {
            String::new()
        } else {
            format!("-{n}")
        };
        let backup = dir.join(format!("{UI_STORAGE_FILE}.corrupt-{stamp}{suffix}"));
        match tmp.persist_noclobber(&backup) {
            Ok(_) => break backup,
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists && n < 1000 => {
                tmp = e.file;
                n += 1;
            }
            Err(e) => return Err(e.error),
        }
    };
    sync_dir(dir);
    // The backup is safe. Left in place, the damaged file would be backed up
    // again at every start; the next write replaces it either way.
    if let Err(e) = std::fs::remove_file(path) {
        eprintln!("[cua-spaces] could not remove {}: {e}", path.display());
    }
    Ok(backup)
}

/// The stored values. A missing file is empty; a damaged one is set aside
/// and starts empty. An error means the file may still hold settings that
/// could not be read or backed up, so it must not be written over.
fn load(path: &Path) -> Result<Values, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Values::new()),
        Err(e) => return Err(format!("could not read {}: {e}", path.display())),
    };
    let damage = match serde_json::from_slice(&bytes) {
        Ok(values) => return Ok(values),
        Err(e) => e,
    };
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let backup = set_aside(path, &bytes, stamp).map_err(|e| {
        format!(
            "{} is damaged ({damage}) and could not be backed up: {e}",
            path.display()
        )
    })?;
    eprintln!(
        "[cua-spaces] {} is damaged ({damage}); kept it as {} and started with empty settings",
        path.display(),
        backup.display()
    );
    Ok(Values::new())
}

/// String values by key, as `localStorage` holds them, in one JSON file.
pub struct UiStorage {
    path: PathBuf,
    /// `None` while the file exists but cannot be read: nothing is written
    /// over it, and every use tries to read it again.
    values: Mutex<Option<Values>>,
}

impl UiStorage {
    /// The storage in `dir`. A missing file starts empty, a damaged one is
    /// kept as a backup, and an unreadable one is left alone (see
    /// [`UiStorage::set`]).
    pub fn in_dir(dir: &Path) -> Self {
        let path = dir.join(UI_STORAGE_FILE);
        let values = load(&path)
            .inspect_err(|e| eprintln!("[cua-spaces] UI settings not loaded: {e}"))
            .ok();
        Self {
            path,
            values: Mutex::new(values),
        }
    }

    /// The values, read again first if the file could not be read before.
    fn loaded(&self) -> (MutexGuard<'_, Option<Values>>, Result<(), String>) {
        let mut values = self.values.lock().unwrap_or_else(|e| e.into_inner());
        let result = if values.is_none() {
            load(&self.path).map(|v| *values = Some(v))
        } else {
            Ok(())
        };
        (values, result)
    }

    /// The file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Everything stored (empty while the file cannot be read).
    pub fn snapshot(&self) -> BTreeMap<String, String> {
        self.loaded().0.clone().unwrap_or_default()
    }

    /// Sets (or with `None` removes) one key and writes the file atomically.
    /// Fails, changing nothing, when the file cannot be read or written.
    pub fn set(&self, key: &str, value: Option<String>) -> Result<(), String> {
        if !valid_key(key) {
            return Err(format!("not a UI storage key: {key}"));
        }
        let (mut values, loaded) = self.loaded();
        loaded.map_err(|e| format!("UI settings not saved: {e}"))?;
        let mut next = values.clone().unwrap_or_default();
        match value {
            Some(v) => next.insert(key.to_string(), v),
            None => next.remove(key),
        };
        let bytes = serde_json::to_vec(&next).map_err(|e| e.to_string())?;
        write_atomically(&self.path, &bytes)
            .map_err(|e| format!("could not write {}: {e}", self.path.display()))?;
        *values = Some(next);
        Ok(())
    }

    /// The script that hands the stored values to a page before it runs.
    pub fn init_script(&self) -> String {
        let json = serde_json::to_string(&self.snapshot())
            .unwrap_or_else(|_| "{}".into())
            .replace('<', "\\u003c");
        format!("window.{UI_STORAGE_GLOBAL} = {json};")
    }

    /// The script that applies one change in an open page.
    pub fn update_script(key: &str, value: Option<&str>) -> String {
        let key = serde_json::to_string(key).unwrap_or_default();
        let assign = match value {
            Some(v) => format!(
                "s[{key}] = {};",
                serde_json::to_string(v)
                    .unwrap_or_default()
                    .replace('<', "\\u003c")
            ),
            None => format!("delete s[{key}];"),
        };
        format!("(function(){{var s=window.{UI_STORAGE_GLOBAL};if(s){{{assign}}}}})();")
    }
}

/// The webview data directory inside the app's data directory.
pub fn webview_data_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("webview")
}

/// The app's data directory (follows `HOME`).
pub fn app_data_dir<R: Runtime>(app: &impl Manager<R>) -> Result<PathBuf, String> {
    app.path()
        .app_data_dir()
        .map_err(|e| format!("no app data directory: {e}"))
}

/// Applies the app's webview data policy to a window about to be built.
pub fn isolate<'a, R: Runtime, M: Manager<R>>(
    builder: tauri::WebviewWindowBuilder<'a, R, M>,
    data_dir: &Path,
    storage: &UiStorage,
) -> tauri::WebviewWindowBuilder<'a, R, M> {
    builder
        .data_directory(webview_data_dir(data_dir))
        .incognito(cfg!(target_os = "macos"))
        .initialization_script(storage.init_script())
}

/// [`isolate`] with the managed [`UiStorage`] and the app's data directory,
/// as a builder method: `WebviewWindowBuilder::new(..)...isolated(&app).build()`.
pub trait IsolateWebview<R: Runtime>: Sized {
    /// Applies the app's webview data policy.
    fn isolated(self, manager: &impl Manager<R>) -> Self;
}

impl<'a, R: Runtime, M: Manager<R>> IsolateWebview<R> for tauri::WebviewWindowBuilder<'a, R, M> {
    fn isolated(self, manager: &impl Manager<R>) -> Self {
        let storage = manager.state::<UiStorageState>();
        match app_data_dir(manager) {
            Ok(dir) => isolate(self, &dir, &storage.0),
            // No data directory: still never persist web data.
            Err(_) => self
                .incognito(true)
                .initialization_script(storage.0.init_script()),
        }
    }
}

/// Tauri-managed [`UiStorage`].
pub struct UiStorageState(pub UiStorage);

/// Saves one `localStorage`-style key (`null` removes it) and applies it in
/// every open window.
#[tauri::command]
pub fn ui_storage_set<R: Runtime>(
    app: tauri::AppHandle<R>,
    state: tauri::State<'_, UiStorageState>,
    key: String,
    value: Option<String>,
) -> Result<(), String> {
    state.0.set(&key, value.clone())?;
    let script = UiStorage::update_script(&key, value.as_deref());
    for window in app.webview_windows().values() {
        let _ = window.eval(&script);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn a_missing_file_starts_empty_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let s = UiStorage::in_dir(&dir.path().join("new"));
        assert!(s.snapshot().is_empty());
        assert!(names(dir.path()).is_empty());
        s.set("k", Some("v".into())).unwrap();
        assert_eq!(names(&dir.path().join("new")), [UI_STORAGE_FILE]);
    }

    #[test]
    fn a_damaged_file_is_backed_up_once_before_anything_is_written() {
        // Cut off, not JSON, empty, and JSON of another shape.
        for damaged in [&b"{\"k\":\"v"[..], b"\xff\x00", b"", b"{\"k\":1}"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(UI_STORAGE_FILE);
            std::fs::write(&path, damaged).unwrap();
            let s = UiStorage::in_dir(dir.path());
            assert!(s.snapshot().is_empty());
            // Another start does not make another backup.
            UiStorage::in_dir(dir.path());
            let found = names(dir.path());
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(found[0].starts_with("ui-storage.json.corrupt-"));
            let backup = dir.path().join(&found[0]);
            s.set("k", Some("new".into())).unwrap();
            assert_eq!(std::fs::read(&backup).unwrap(), damaged);
            #[cfg(unix)]
            assert_eq!(mode(&backup), 0o600);
            assert_eq!(UiStorage::in_dir(dir.path()).snapshot()["k"], "new");
        }
    }

    #[test]
    fn a_backup_never_replaces_an_earlier_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(UI_STORAGE_FILE);
        for (bytes, name) in [
            (b"one", "ui-storage.json.corrupt-5"),
            (b"two", "ui-storage.json.corrupt-5-1"),
            (b"six", "ui-storage.json.corrupt-5-2"),
        ] {
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(set_aside(&path, bytes, 5).unwrap(), dir.path().join(name));
            assert!(!path.exists());
        }
        let first = dir.path().join("ui-storage.json.corrupt-5");
        assert_eq!(std::fs::read(first).unwrap(), b"one");
        assert_eq!(names(dir.path()).len(), 3);
    }

    /// A directory in the file's place fails to read with an error other than
    /// `NotFound`, for every user.
    #[test]
    fn an_unreadable_file_is_never_written_over_and_is_read_again_later() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(UI_STORAGE_FILE);
        std::fs::create_dir(&path).unwrap();
        let s = UiStorage::in_dir(dir.path());
        assert!(s.snapshot().is_empty());
        let error = s.set("k", Some("v".into())).unwrap_err();
        assert!(error.contains("could not read"), "{error}");
        assert!(path.is_dir());
        assert_eq!(names(dir.path()), [UI_STORAGE_FILE]);
        // Readable again: the old settings are kept beside the new one.
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, br#"{"old":"1"}"#).unwrap();
        s.set("k", Some("v".into())).unwrap();
        let stored = UiStorage::in_dir(dir.path()).snapshot();
        assert_eq!((&*stored["old"], &*stored["k"]), ("1", "v"));
    }

    #[cfg(unix)]
    #[test]
    fn a_file_without_read_permission_keeps_its_settings() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(UI_STORAGE_FILE);
        let chmod =
            |m| std::fs::set_permissions(&path, std::fs::Permissions::from_mode(m)).unwrap();
        std::fs::write(&path, br#"{"old":"1"}"#).unwrap();
        chmod(0o000);
        if std::fs::read(&path).is_ok() {
            return; // Root reads it anyway.
        }
        let s = UiStorage::in_dir(dir.path());
        assert!(s.set("k", Some("v".into())).is_err());
        chmod(0o600);
        assert_eq!(std::fs::read(&path).unwrap(), br#"{"old":"1"}"#);
        assert_eq!(s.snapshot()["old"], "1");
    }

    #[cfg(unix)]
    #[test]
    fn a_damaged_file_that_cannot_be_backed_up_is_left_alone() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(UI_STORAGE_FILE);
        let chmod =
            |m| std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(m)).unwrap();
        std::fs::write(&path, b"{").unwrap();
        chmod(0o500);
        if tempfile::NamedTempFile::new_in(dir.path()).is_ok() {
            return; // Root writes there anyway.
        }
        let s = UiStorage::in_dir(dir.path());
        let error = s.set("k", Some("v".into())).unwrap_err();
        chmod(0o700);
        assert!(error.contains("could not be backed up"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), b"{");
    }

    #[test]
    fn a_write_replaces_the_file_whole_and_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(UI_STORAGE_FILE);
        std::fs::write(&path, br#"{"k":"a long value from before"}"#).unwrap();
        // A second name for the old file: an in-place write would change it.
        let old = dir.path().join("old");
        std::fs::hard_link(&path, &old).unwrap();
        let s = UiStorage::in_dir(dir.path());
        s.set("k", Some("v".into())).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), br#"{"k":"v"}"#);
        assert_eq!(
            std::fs::read(&old).unwrap(),
            br#"{"k":"a long value from before"}"#
        );
        #[cfg(unix)]
        assert_eq!(mode(&path), 0o600);
        assert_eq!(names(dir.path()), ["old", UI_STORAGE_FILE]);
    }

    #[test]
    fn a_failed_write_changes_nothing_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let s = UiStorage::in_dir(dir.path());
        s.set("k", Some("old".into())).unwrap();
        std::fs::remove_file(s.path()).unwrap();
        std::fs::create_dir(s.path()).unwrap();
        assert!(s.set("k", Some("new".into())).is_err());
        assert_eq!(s.snapshot()["k"], "old");
        assert_eq!(names(dir.path()), [UI_STORAGE_FILE]);
    }

    #[test]
    fn set_persists_reloads_and_removes() {
        let dir = tempfile::tempdir().unwrap();
        let s = UiStorage::in_dir(dir.path());
        s.set("cua.settings.menuBar", Some("true".into())).unwrap();
        let again = UiStorage::in_dir(dir.path());
        assert_eq!(
            again
                .snapshot()
                .get("cua.settings.menuBar")
                .map(String::as_str),
            Some("true")
        );
        again.set("cua.settings.menuBar", None).unwrap();
        assert!(UiStorage::in_dir(dir.path()).snapshot().is_empty());
        assert_eq!(s.path(), dir.path().join(UI_STORAGE_FILE));
        assert!(s.set("../x", Some("1".into())).is_err());
    }

    #[test]
    fn scripts_assign_the_global_and_escape_markup() {
        let dir = tempfile::tempdir().unwrap();
        let s = UiStorage::in_dir(dir.path());
        s.set("k", Some("</script>".into())).unwrap();
        let init = s.init_script();
        assert!(init.starts_with("window.__CUA_UI_STORAGE__ = {"));
        assert!(!init.contains("</script>"));
        let up = UiStorage::update_script("k", Some("</x>"));
        assert!(up.contains("s[\"k\"] = \"\\u003c/x>\";"), "{up}");
        assert!(UiStorage::update_script("k", None).contains("delete s[\"k\"];"));
    }
}
