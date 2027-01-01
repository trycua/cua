// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Chrome / Chromium import: land the canonical (Linux) bundle layout in the
//! destination platform's real Chrome user-data dir and relaunch that
//! platform's Chrome, so a macOS guest receives the profile where macOS
//! Chrome reads it (not a Linux `.config` path macOS Chrome ignores).

use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use cua_teleport_bundle::bundle::{BundleReader, DEFAULT_MAX_TOTAL_BYTES};
use cua_teleport_bundle::chromium_crypto;
use cua_teleport_bundle::cookies::COOKIES_ENTRY;
use cua_teleport_bundle::layout::chrome::{
    land_path, launch_program_for, user_data_dir_for, DISPLAY, ID, LINUX_BROWSERS, TABS_JSON,
};
use cua_teleport_bundle::local_storage::LOCAL_STORAGE_ENTRY;
use cua_teleport_bundle::logins::LOGINS_ENTRY;
use cua_teleport_bundle::{LaunchSpec, Platform, WindowRestore};

use super::{note_left_out, tab_urls, write_entry};
use crate::host::{default_host, HostEffects};
use crate::{ImportProvider, ImportRecord, Result};

/// Part of the executable path of every process of the destination's Google
/// Chrome (the main process and its helpers all live inside the bundle).
const MACOS_EXECUTABLES: &str = "/Google Chrome.app/Contents/";

/// What `ps` calls the browsers of [`LINUX_BROWSERS`]: the program their
/// launchers start, which the kernel cuts to 15 bytes.
const LINUX_EXECUTABLES: &[&str] = &["chrome", "chromium", "chromium-browse"];

/// The PID of the browser that has the profiles in `user_data_dir` open.
/// Chromium names it in a symlink there, as `<host name>-<pid>`. A browser that
/// crashed leaves the link behind, so the PID says nothing on its own.
fn profile_holder(user_data_dir: &Path) -> Option<u32> {
    let holder = std::fs::read_link(user_data_dir.join("SingletonLock")).ok()?;
    holder.to_str()?.rsplit_once('-')?.1.parse().ok()
}

/// Where, relative to the home, an import leaves a note that a signed-in
/// browser is available, for agents and people to find.
pub const SIGNED_IN_BROWSER_NOTE: &str = ".cua/teleport/signed-in-browser.json";

/// Whether a program (absolute path, or a name on `PATH`) exists.
pub type ProgramProbe = Arc<dyn Fn(&str) -> bool + Send + Sync>;

fn program_exists(program: &str) -> bool {
    let path = Path::new(program);
    if path.is_absolute() {
        return path.is_file();
    }
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
        .unwrap_or(false)
}

/// The Chrome/Chromium importer.
pub struct ChromeImporter {
    /// Finds which browser a Linux guest has.
    probe: ProgramProbe,
    max_total_bytes: u64,
    /// Ensuring this destination's own Safe Storage key (never the source's)
    /// goes through this host, like every other Keychain effect.
    host: Arc<dyn HostEffects>,
}

impl Default for ChromeImporter {
    fn default() -> Self {
        Self::new()
    }
}

impl ChromeImporter {
    pub fn new() -> Self {
        Self {
            probe: Arc::new(program_exists),
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            host: default_host(),
        }
    }

    /// Looks for the Linux guest's browser with `probe` instead of the
    /// guest's own `PATH` and files.
    pub fn with_program_probe(mut self, probe: ProgramProbe) -> Self {
        self.probe = probe;
        self
    }

    /// The browser an import into `platform` lands in and launches: Chrome
    /// on macOS and Windows; on Linux the first of
    /// [`LINUX_BROWSERS`] the guest has (Google Chrome, else Chromium, as the
    /// Spaces image ships), falling back to Google Chrome so a missing
    /// browser reads as "google-chrome: not found".
    fn target(&self, platform: Platform) -> Target {
        match platform {
            Platform::Linux => {
                let b = LINUX_BROWSERS
                    .iter()
                    .find(|b| (self.probe)(b.program))
                    .unwrap_or(&LINUX_BROWSERS[0]);
                Target {
                    name: b.name,
                    program: b.program.to_string(),
                    user_data_dir: b.user_data_dir,
                }
            }
            _ => Target {
                name: "google-chrome",
                program: launch_program_for(platform),
                user_data_dir: user_data_dir_for(platform),
            },
        }
    }

    /// Set the total-size guard for imported bundles.
    pub fn with_max_total_bytes(mut self, bytes: u64) -> Self {
        self.max_total_bytes = bytes;
        self
    }

    /// Act on `host` instead of [`default_host`].
    pub fn with_host(mut self, host: Arc<dyn HostEffects>) -> Self {
        self.host = host;
        self
    }
}

/// The browser an import lands in.
struct Target {
    name: &'static str,
    program: String,
    /// Relative to the home.
    user_data_dir: &'static str,
}

/// Writes localStorage items into `profile_dir`'s `Local State/leveldb`
/// (`Local Storage/leveldb`), beside what the browser already holds. The
/// destination browser is not running (the import stopped it, and launches it
/// afterwards), so LevelDB's lock is free. A store this import creates is ledgered with its
/// files so a wipe removes it.
pub(crate) fn write_local_storage(
    profile_dir: &Path,
    items: &[cua_teleport_bundle::local_storage::LocalStorageItem],
    record: &mut ImportRecord,
) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    let store = cua_chromium_storage::store_dir(profile_dir);
    record.guard(&store)?;
    let existed = store.is_dir();
    if existed {
        for entry in std::fs::read_dir(&store)? {
            record.guard(&entry?.path())?;
        }
    } else {
        record.create_dir_all(&store)?;
        // It stands for the whole store: an import that is cut off while the
        // store is written takes every file of it away again.
        record.file_created(&store.join("CURRENT"))?;
    }
    // What is overwritten goes into the ledger, so a wipe puts it back.
    let before = if existed {
        cua_chromium_storage::read(&store)
            .map_err(|e| crate::TeleportError::Provider(e.to_string()))?
    } else {
        Vec::new()
    };
    let now = crate::cookies::chrome_now_utc();
    // In the journal before the store holds them: they are the session itself.
    let mut names = storage_keys(items, now)?;
    // An origin that has values has its own `META:`, or gets one below.
    names.meta_keys.retain(|meta| {
        let mut before = before.iter();
        !before.any(|old| meta.strip_prefix(b"META:") == Some(old.origin.as_bytes()))
    });
    record.writing_local_storage(&store, items, before, &names)?;
    let written = cua_chromium_storage::write(&store, items, now);
    if !existed {
        // Also after a failed write, so what it left is undone.
        for entry in std::fs::read_dir(&store)? {
            record.file_created(&entry?.path())?;
        }
    }
    let mut written = written.map_err(|e| crate::TeleportError::Provider(e.to_string()))?;
    written
        .meta_keys
        .retain(|meta| !names.meta_keys.contains(meta));
    written.keys.clear();
    Ok(record.writing_local_storage(&store, &[], Vec::new(), &written)?)
}

/// The keys that writing `items` into an empty store makes, from doing so in a
/// scratch store without the values.
fn storage_keys(
    items: &[cua_teleport_bundle::local_storage::LocalStorageItem],
    now: i64,
) -> Result<cua_chromium_storage::Written> {
    let names: Vec<_> = items
        .iter()
        .map(
            |item| cua_teleport_bundle::local_storage::LocalStorageItem {
                origin: item.origin.clone(),
                key: item.key.clone(),
                value: String::new(),
                key_raw: item.key_raw.clone(),
                value_raw: None,
            },
        )
        .collect();
    let scratch = tempfile::tempdir()?;
    cua_chromium_storage::write(scratch.path(), &names, now)
        .map_err(|e| crate::TeleportError::Provider(e.to_string()))
}

/// Records "a signed-in browser is available: chromium, profile Default" in
/// the guest (a small JSON file under `~/.cua/teleport/`, ledgered so a wipe
/// removes it) and tells the client in a notice. Names no cookie or value.
fn note_signed_in_browser(
    dest_home: &Path,
    target: &Target,
    user_data_dir: &Path,
    source_profile: Option<&str>,
    record: &mut ImportRecord,
) -> Result<()> {
    let note = serde_json::json!({
        "signed_in_browser": true,
        "browser": target.name,
        "program": target.program,
        "user_data_dir": user_data_dir,
        "profile": "Default",
        "source_profile": source_profile,
        "launch": format!("{} --user-data-dir={:?}", target.program, user_data_dir.display().to_string()),
    });
    let path = dest_home.join(SIGNED_IN_BROWSER_NOTE);
    // Readable by the agents and people it is for, directories included.
    if let Some(dir) = path.parent() {
        record.create_shared_dir_all(dir)?;
    }
    record.write_file(
        &path,
        0o644,
        &serde_json::to_vec_pretty(&note).unwrap_or_default(),
    )?;
    record.notices.push(format!(
        "Signed-in browser available: {}, profile Default ({}). Details in ~/{SIGNED_IN_BROWSER_NOTE}.",
        target.name,
        user_data_dir.display()
    ));
    Ok(())
}

impl ImportProvider for ChromeImporter {
    fn id(&self) -> &str {
        ID
    }

    fn display_name(&self) -> &str {
        DISPLAY
    }

    fn import_recorded(
        &self,
        bundle: &mut dyn Read,
        dest_home: &Path,
        platform: Platform,
        record: &mut ImportRecord,
    ) -> Result<LaunchSpec> {
        let mut reader = BundleReader::open_with_limit(bundle, self.max_total_bytes)?;
        let target = self.target(platform);
        // Stop a running Chrome BEFORE touching its profile. A Chrome
        // the user already opened in the Space (the usual case once it has been
        // "opened once") holds the Cookies database open, caches the Safe
        // Storage key it read at startup, and would keep serving its old
        // signed-out session: the launch below is `open -a`, which only focuses
        // an app that is already running. Quitting it makes the teleport land,
        // and the relaunch read the key this import installed.
        match platform {
            Platform::MacOS => super::terminate_running(&*self.host, dest_home, &|p| {
                p.executable.contains(MACOS_EXECUTABLES)
            }),
            // Only the one that has this profile open: test runners and agents
            // start a `chrome` of their own, on profiles of their own.
            Platform::Linux => {
                if let Some(holder) = profile_holder(&dest_home.join(target.user_data_dir)) {
                    super::terminate_running(&*self.host, dest_home, &|p| {
                        p.pid == holder && LINUX_EXECUTABLES.contains(&p.executable)
                    });
                }
            }
            Platform::Windows => {}
        }
        let mut source_profile: Option<String> = None;
        let mut tabs: Vec<String> = Vec::new();
        let mut cookies_entry: Option<Vec<u8>> = None;
        let mut local_storage_entry: Option<Vec<u8>> = None;
        let mut logins_entry: Option<Vec<u8>> = None;
        let mut left_out = 0;

        while let Some(entry) = reader.next_entry()? {
            if entry.rel_path == TABS_JSON {
                tabs = tab_urls(&entry.bytes, record);
                continue;
            }
            // Decrypted cookies (from the Keyvault): re-encrypted under this
            // destination's OWN Safe Storage key below, never written
            // verbatim like an ordinary entry -- the source's key never
            // reaches this process, so a raw `encrypted_value` copy would be
            // undecryptable here anyway.
            if entry.rel_path == COOKIES_ENTRY {
                cookies_entry = Some(entry.bytes);
                continue;
            }
            // localStorage values: written into the destination's own
            // `Local Storage` LevelDB below (a raw copy of the sender's
            // LevelDB files would replace whatever the destination has).
            // Saved passwords the user ticked: re-encrypted under this
            // destination's own key below, like the cookies.
            if entry.rel_path == LOGINS_ENTRY {
                logins_entry = Some(entry.bytes);
                continue;
            }
            if entry.rel_path == LOCAL_STORAGE_ENTRY {
                local_storage_entry = Some(entry.bytes);
                continue;
            }
            // One profile directory for the whole capture: the sender's
            // `Profile 1` and the cookies below all land in `Default`.
            // What is not a session file of a profile lands nowhere.
            let Some((landed, profile)) = land_path(&entry.rel_path, target.user_data_dir) else {
                left_out += 1;
                continue;
            };
            source_profile.get_or_insert_with(|| profile.to_string());
            write_entry(&dest_home.join(landed), &entry, record)?;
        }
        note_left_out(left_out, record);

        let user_data_dir = dest_home.join(target.user_data_dir);
        if let Some(bytes) = cookies_entry {
            let items = cua_teleport_bundle::cookies::parse(&bytes);
            if !items.is_empty() {
                // A capture names one profile, always landed at "Default"
                // here, where the files above land too.
                let profile_dir = user_data_dir.join("Default");
                let service = chromium_crypto::macos_safe_storage_service(ID)
                    .unwrap_or("Chrome Safe Storage");
                crate::cookies::install_cookies(
                    &*self.host,
                    &profile_dir,
                    service,
                    platform,
                    &items,
                    record,
                )?;
            }
        }
        if let Some(bytes) = logins_entry {
            let items = cua_teleport_bundle::logins::parse(&bytes);
            if !items.is_empty() {
                let service = chromium_crypto::macos_safe_storage_service(ID)
                    .unwrap_or("Chrome Safe Storage");
                crate::logins::install_logins(
                    &*self.host,
                    &user_data_dir.join("Default"),
                    service,
                    platform,
                    &items,
                    record,
                )?;
            }
        }
        if let Some(bytes) = local_storage_entry {
            let items = cua_teleport_bundle::local_storage::parse(&bytes);
            // Same single-profile scope as the cookies above.
            write_local_storage(&user_data_dir.join("Default"), &items, record)?;
        }
        // Suppress the first-run/onboarding flow: on a freshly-imported profile it
        // starts its own new-tab session and discards the transferred session that
        // `--restore-last-session` would otherwise reopen.
        let mut args = vec![
            format!("--user-data-dir={}", user_data_dir.display()),
            "--no-first-run".to_string(),
            "--no-default-browser-check".to_string(),
        ];
        if tabs.is_empty() {
            args.push("--restore-last-session".to_string());
        } else {
            args.extend(tabs.iter().cloned());
        }

        note_signed_in_browser(
            dest_home,
            &target,
            &user_data_dir,
            source_profile.as_deref(),
            record,
        )?;
        Ok(LaunchSpec {
            program: target.program,
            args,
            env: Vec::new(),
            cwd: None,
            restore_windows: vec![WindowRestore {
                title: None,
                urls: tabs,
            }],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::importers::fixtures::bundle;
    use std::io::Cursor;

    fn profile_bundle(tabs: &[u8]) -> Vec<u8> {
        bundle(
            "chrome",
            &[
                ("tabs.json", 0o644, tabs),
                (
                    ".config/google-chrome/Default/Cookies",
                    0o600,
                    b"cookie-bytes",
                ),
                (
                    ".config/google-chrome/Default/Preferences",
                    0o600,
                    b"{\"profile\":1}",
                ),
                (
                    ".config/google-chrome/Default/Bookmarks",
                    0o600,
                    b"{\"roots\":{}}",
                ),
                (
                    ".config/google-chrome/Default/Local Storage/leveldb.log",
                    0o600,
                    b"ls-bytes",
                ),
            ],
        )
    }

    #[test]
    fn import_lands_in_the_linux_profile_and_restores_the_session() {
        let dest = tempfile::tempdir().unwrap();
        let spec = ChromeImporter::new()
            .with_program_probe(Arc::new(|p| p == "google-chrome"))
            .import_to(
                &mut Cursor::new(profile_bundle(b"[]")),
                dest.path(),
                Platform::Linux,
            )
            .unwrap();
        let profile_root = dest.path().join(".config/google-chrome/Default");
        assert_eq!(
            std::fs::read(profile_root.join("Cookies")).unwrap(),
            b"cookie-bytes"
        );
        assert_eq!(
            std::fs::read(profile_root.join("Local Storage/leveldb.log")).unwrap(),
            b"ls-bytes"
        );
        // tabs.json is consumed, not written.
        assert!(!dest.path().join("tabs.json").exists());
        assert_eq!(spec.program, "google-chrome");
        assert!(spec
            .args
            .iter()
            .any(|arg| arg.starts_with("--user-data-dir=")));
        // No tabs -> restore-last-session fallback.
        assert!(spec.args.iter().any(|arg| arg == "--restore-last-session"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(profile_root.join("Cookies"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    /// The Spaces Linux image has Chromium and no Google Chrome: the capture
    /// lands in Chromium's own profile (`~/.config/chromium/Default`), a
    /// sender's `Profile 1` and the cookies share that one profile, the launch
    /// is Chromium's wrapper, and the guest records that a signed-in browser
    /// is available.
    #[test]
    fn a_chromium_only_guest_gets_one_chromium_profile_and_a_note() {
        use cua_teleport_bundle::cookies::CookieItem;
        let dest = tempfile::tempdir().unwrap();
        let profile = dest.path().join(".config/chromium/Default");
        std::fs::create_dir_all(&profile).unwrap();
        {
            let conn = rusqlite::Connection::open(profile.join("Cookies")).unwrap();
            conn.execute_batch(
                "CREATE TABLE cookies (
                    creation_utc INTEGER NOT NULL, host_key TEXT NOT NULL, name TEXT NOT NULL,
                    value TEXT NOT NULL DEFAULT '', encrypted_value BLOB NOT NULL DEFAULT '',
                    path TEXT NOT NULL, expires_utc INTEGER NOT NULL,
                    is_secure INTEGER NOT NULL DEFAULT 0, is_httponly INTEGER NOT NULL DEFAULT 0,
                    samesite INTEGER NOT NULL DEFAULT -1,
                    UNIQUE (host_key, name, path)
                );",
            )
            .unwrap();
        }
        let cookies_json = cua_teleport_bundle::cookies::serialize(&[CookieItem {
            host_key: ".github.com".into(),
            name: "user_session".into(),
            value: b"gh-session-value".to_vec(),
            path: "/".into(),
            expires_utc: 0,
            is_secure: true,
            is_httponly: true,
            samesite: 1,
            extra: Default::default(),
        }]);
        let bytes = bundle(
            "chrome",
            &[
                ("tabs.json", 0o644, b"[]"),
                (COOKIES_ENTRY, 0o600, &cookies_json),
                (
                    ".config/google-chrome/Profile 1/Bookmarks",
                    0o600,
                    b"{\"roots\":{}}",
                ),
            ],
        );
        let mut record = ImportRecord::default();
        let spec = ChromeImporter::new()
            .with_program_probe(Arc::new(|p| p == "/opt/cua/bin/cua-chromium"))
            .import_recorded(
                &mut Cursor::new(bytes),
                dest.path(),
                Platform::Linux,
                &mut record,
            )
            .unwrap();
        assert_eq!(spec.program, "/opt/cua/bin/cua-chromium");
        assert!(
            spec.args.contains(&format!(
                "--user-data-dir={}",
                dest.path().join(".config/chromium").display()
            )),
            "{:?}",
            spec.args
        );
        // The sender's Profile 1 file and the cookies are in the same profile.
        assert_eq!(
            std::fs::read(profile.join("Bookmarks")).unwrap(),
            b"{\"roots\":{}}"
        );
        assert!(!dest.path().join(".config/chromium/Profile 1").exists());
        assert!(!dest.path().join(".config/google-chrome").exists());
        let conn = rusqlite::Connection::open(profile.join("Cookies")).unwrap();
        let n: i64 = conn
            .query_row(
                "SELECT count(*) FROM cookies WHERE name = 'user_session'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
        // The guest says a signed-in browser is there, and where.
        let note: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dest.path().join(SIGNED_IN_BROWSER_NOTE)).unwrap(),
        )
        .unwrap();
        assert_eq!(note["signed_in_browser"], true);
        assert_eq!(note["browser"], "chromium");
        assert_eq!(note["profile"], "Default");
        assert_eq!(note["source_profile"], "Profile 1");
        assert!(
            record
                .notices
                .iter()
                .any(|n| n.starts_with("Signed-in browser available: chromium, profile Default")),
            "{:?}",
            record.notices
        );
        // The note is ledgered, so a wipe removes it.
        assert!(record.wrote(&dest.path().join(SIGNED_IN_BROWSER_NOTE)));
        // Neither the note nor the notice carries a cookie value.
        assert!(
            !std::fs::read_to_string(dest.path().join(SIGNED_IN_BROWSER_NOTE))
                .unwrap()
                .contains("gh-session-value")
        );
    }

    /// Drift guard: the browser the Spaces Linux image launches (its
    /// `launch_app` claim) is one the importer knows how to land in and start.
    #[test]
    fn the_linux_images_browser_is_one_the_importer_launches() {
        let image = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../images/linux/image.json");
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(image).unwrap()).unwrap();
        fn find(v: &serde_json::Value) -> Option<String> {
            match v {
                serde_json::Value::Object(m) => m
                    .get("launch_app")
                    .and_then(|l| l.get("app"))
                    .and_then(|a| a.as_str().map(str::to_string))
                    .or_else(|| m.values().find_map(find)),
                serde_json::Value::Array(a) => a.iter().find_map(find),
                _ => None,
            }
        }
        let launch = find(&json).expect("launch_app.app in the Linux image.json");
        assert!(
            LINUX_BROWSERS.iter().any(|b| b.program == launch),
            "{launch} is not in LINUX_BROWSERS"
        );
    }

    /// The Chromium that has the profile open is stopped before its stores are
    /// replaced. One on another profile, as test runners start them, goes on, and
    /// so does whatever has the PID of a browser that crashed.
    #[cfg(unix)]
    #[test]
    fn a_running_linux_browser_is_stopped_only_when_it_has_the_profile_open() {
        use crate::importers::fixtures::{host_running, kills};
        let running = ["chrome", "chromium", "vim"];
        for (lock, stopped) in [
            (Some("my-space-4002"), Some("4002")),
            (Some("my-space-4003"), None),
            (Some("my-space-4999"), None),
            (Some("nonsense"), None),
            (None, None),
        ] {
            let dest = tempfile::tempdir().unwrap();
            let user_data = dest.path().join(".config/chromium");
            std::fs::create_dir_all(&user_data).unwrap();
            if let Some(lock) = lock {
                std::os::unix::fs::symlink(lock, user_data.join("SingletonLock")).unwrap();
            }
            let host = host_running(&running);
            ChromeImporter::new()
                .with_program_probe(Arc::new(|p| p == "chromium"))
                .with_host(host.clone())
                .import_to(
                    &mut Cursor::new(profile_bundle(b"[]")),
                    dest.path(),
                    Platform::Linux,
                )
                .unwrap();
            let expected: Vec<_> = stopped.iter().map(|pid| ["-TERM", *pid]).collect();
            assert_eq!(kills(&host), expected, "{lock:?}");
        }
    }

    /// With neither browser installed the launch names Google Chrome, as before.
    #[test]
    fn a_guest_with_no_browser_falls_back_to_google_chrome() {
        let dest = tempfile::tempdir().unwrap();
        let spec = ChromeImporter::new()
            .with_program_probe(Arc::new(|_| false))
            .import_to(
                &mut Cursor::new(profile_bundle(b"[]")),
                dest.path(),
                Platform::Linux,
            )
            .unwrap();
        assert_eq!(spec.program, "google-chrome");
        assert!(dest
            .path()
            .join(".config/google-chrome/Default/Cookies")
            .exists());
    }

    #[test]
    fn import_lands_in_the_macos_chrome_profile() {
        // A macOS guest must receive the profile where macOS Chrome actually
        // reads it (~/Library/Application Support/Google/Chrome), NOT the Linux
        // .config path that macOS Chrome ignores — the teleport-into-Lume bug.
        let dest = tempfile::tempdir().unwrap();
        let spec = ChromeImporter::new()
            .import_to(
                &mut Cursor::new(profile_bundle(
                    br#"["https://a.example/","https://b.example/"]"#,
                )),
                dest.path(),
                Platform::MacOS,
            )
            .unwrap();
        let mac_root = dest
            .path()
            .join("Library/Application Support/Google/Chrome/Default");
        assert_eq!(
            std::fs::read(mac_root.join("Bookmarks")).unwrap(),
            b"{\"roots\":{}}"
        );
        assert!(
            !dest.path().join(".config/google-chrome").exists(),
            "must not write the Linux layout on a macOS import"
        );
        assert_eq!(
            spec.program,
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
        );
        let uddir = format!(
            "--user-data-dir={}",
            dest.path()
                .join("Library/Application Support/Google/Chrome")
                .display()
        );
        assert!(spec.args.contains(&uddir), "{:?}", spec.args);
        // Tabs reopen as arguments, in order, instead of restore-last-session.
        assert!(!spec.args.iter().any(|a| a == "--restore-last-session"));
        assert_eq!(
            spec.restore_windows[0].urls,
            ["https://a.example/", "https://b.example/"]
        );
    }

    #[test]
    fn tampered_bundle_is_refused_before_anything_lands() {
        let mut bytes = profile_bundle(b"[]");
        let needle = b"cookie-bytes";
        let pos = bytes
            .windows(needle.len())
            .position(|w| w == needle)
            .unwrap();
        bytes[pos] ^= 0xff;
        let dest = tempfile::tempdir().unwrap();
        assert!(ChromeImporter::new()
            .import_to(&mut Cursor::new(bytes), dest.path(), Platform::Linux)
            .is_err());
        assert!(!dest
            .path()
            .join(".config/google-chrome/Default/Cookies")
            .exists());
    }

    /// End-to-end through the public `ImportProvider` seam: a bundle whose
    /// `cookies.json` (Keyvault-decrypted, plaintext on the wire inside the
    /// checksummed bundle) carries one cookie lands it, re-encrypted, in the
    /// destination's own `Cookies` database -- readable back with the FIXED
    /// Linux `v10` key a real Linux Chrome derives on its own (no Keychain
    /// involved, so this needs no host scripting to be deterministic).
    #[test]
    fn cookies_entry_is_reencrypted_under_the_destinations_own_key_not_written_verbatim() {
        use cua_teleport_bundle::cookies::CookieItem;

        let dest = tempfile::tempdir().unwrap();
        let profile = dest.path().join(".config/google-chrome/Default");
        std::fs::create_dir_all(&profile).unwrap();
        // A `Cookies` database this guest's Chrome already created (the
        // "after Chrome's first run" precondition `install_cookies`
        // documents): minimal but matches Chrome's real column names.
        {
            let conn = rusqlite::Connection::open(profile.join("Cookies")).unwrap();
            conn.execute_batch(
                "CREATE TABLE cookies (
                    creation_utc INTEGER NOT NULL, host_key TEXT NOT NULL, name TEXT NOT NULL,
                    value TEXT NOT NULL DEFAULT '', encrypted_value BLOB NOT NULL DEFAULT '',
                    path TEXT NOT NULL, expires_utc INTEGER NOT NULL,
                    is_secure INTEGER NOT NULL DEFAULT 0, is_httponly INTEGER NOT NULL DEFAULT 0,
                    samesite INTEGER NOT NULL DEFAULT -1,
                    UNIQUE (host_key, name, path)
                );",
            )
            .unwrap();
        }

        let cookies_json = cua_teleport_bundle::cookies::serialize(&[CookieItem {
            host_key: ".github.com".into(),
            name: "user_session".into(),
            value: b"gh-session-value".to_vec(),
            path: "/".into(),
            expires_utc: 0,
            is_secure: true,
            is_httponly: true,
            samesite: 1,
            extra: Default::default(),
        }]);
        let bundle_bytes = bundle(
            "chrome",
            &[
                ("tabs.json", 0o644, b"[]"),
                (COOKIES_ENTRY, 0o600, &cookies_json),
            ],
        );

        ChromeImporter::new()
            .import_to(&mut Cursor::new(bundle_bytes), dest.path(), Platform::Linux)
            .unwrap();

        // Not written verbatim: the reserved entry never lands as a file.
        assert!(!dest.path().join(COOKIES_ENTRY).exists());

        let conn = rusqlite::Connection::open(profile.join("Cookies")).unwrap();
        let encrypted: Vec<u8> = conn
            .query_row(
                "SELECT encrypted_value FROM cookies WHERE host_key = '.github.com'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(encrypted.starts_with(b"v10"));
        let key = chromium_crypto::derive_key(
            chromium_crypto::LINUX_V10_PASSWORD,
            chromium_crypto::LINUX_V10_PBKDF2_ROUNDS,
        );
        let plain = chromium_crypto::decrypt_prefixed(&key, &encrypted)
            .unwrap()
            .1;
        assert_eq!(&*plain, b"gh-session-value");
    }

    /// localStorage from the Keyvault lands in the destination's own
    /// `Local Storage` LevelDB, beside what that browser already held, and a
    /// wipe takes out exactly the keys the import wrote.
    #[test]
    fn local_storage_is_written_into_the_destinations_leveldb_and_wiped_by_key() {
        use cua_teleport_bundle::local_storage::{serialize, LocalStorageItem};
        let dest = tempfile::tempdir().unwrap();
        let store = dest
            .path()
            .join("Library/Application Support/Google/Chrome/Default/Local Storage/leveldb");
        // The destination already has a value of its own.
        let own = LocalStorageItem {
            origin: "https://mine.example".into(),
            key: "keep".into(),
            value: "me".into(),
            key_raw: None,
            value_raw: None,
        };
        cua_chromium_storage::write(&store, &[own], 1).unwrap();
        let item = |origin: &str, key: &str, value: &str| LocalStorageItem {
            origin: origin.into(),
            key: key.into(),
            value: value.into(),
            key_raw: None,
            value_raw: None,
        };
        let json = serialize(&[
            item("https://github.com", "color_mode", "dark"),
            item("https://github.com", "名前", "値"),
        ]);
        let bundle_bytes = bundle(
            "chrome",
            &[
                ("tabs.json", 0o644, b"[]"),
                (LOCAL_STORAGE_ENTRY, 0o600, &json),
            ],
        );
        let mut record = ImportRecord::default();
        ChromeImporter::new()
            .import_recorded(
                &mut Cursor::new(bundle_bytes),
                dest.path(),
                Platform::MacOS,
                &mut record,
            )
            .unwrap();
        // Not written as a file, and the sender's names are the destination's.
        assert!(!dest.path().join(LOCAL_STORAGE_ENTRY).exists());
        let mut got = cua_chromium_storage::read(&store).unwrap();
        got.sort_by(|a, b| (&a.origin, &a.key).cmp(&(&b.origin, &b.key)));
        let names: Vec<(&str, &str, &str)> = got
            .iter()
            .map(|i| (i.origin.as_str(), i.key.as_str(), i.value.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("https://github.com", "color_mode", "dark"),
                ("https://github.com", "名前", "値"),
                ("https://mine.example", "keep", "me"),
            ]
        );
        // Wipe removes the import's keys and leaves the browser's own.
        let ledger = crate::ledger::Ledger::new("i1", "chrome", &record, 0, 1);
        let report = crate::ledger::wipe(&ledger, dest.path(), &crate::host::FakeHost::new());
        assert!(report.complete(), "{:?}", report.errors);
        assert_eq!(
            report.local_storage_keys_removed, 3,
            "two values and the new origin META"
        );
        let left = cua_chromium_storage::read(&store).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].origin, "https://mine.example");
        // A second wipe finds nothing to remove.
        let again = crate::ledger::wipe(&ledger, dest.path(), &crate::host::FakeHost::new());
        assert_eq!(again.local_storage_keys_removed, 0);
    }

    fn token() -> cua_teleport_bundle::local_storage::LocalStorageItem {
        cua_teleport_bundle::local_storage::LocalStorageItem {
            origin: "https://app.example".into(),
            key: "token".into(),
            value: "theirs".into(),
            key_raw: None,
            value_raw: None,
        }
    }

    /// Nothing reaches the browser's store that the journal cannot name first:
    /// an import cut off in between would leave the session behind.
    #[test]
    fn local_storage_that_cannot_be_journaled_is_not_written() {
        let home = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let profile = home.path().join("Default");
        let store = cua_chromium_storage::store_dir(&profile);
        let mut own = token();
        own.value = "mine".into();
        cua_chromium_storage::write(&store, &[own], 1).unwrap();
        let ledgers = crate::ledger::LedgerStore::new(state.path().join("ledger"));
        let mut record = ledgers.begin(home.path(), "i", ID).unwrap();
        let journal = crate::backups::journal_path(&ledgers.root().join("backups"), record.seq);
        std::fs::create_dir_all(&journal).unwrap();

        assert!(write_local_storage(&profile, &[token()], &mut record).is_err());
        let left = cua_chromium_storage::read(&store).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].value, "mine");
    }

    /// Cut off right after the new store was written: all of it goes.
    #[test]
    fn a_new_local_storage_store_of_an_import_that_was_cut_off_is_removed() {
        let home = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let profile = home.path().join("Default");
        let ledgers = crate::ledger::LedgerStore::new(state.path().join("ledger"));
        let mut record = ledgers.begin(home.path(), "i", ID).unwrap();
        write_local_storage(&profile, &[token()], &mut record).unwrap();
        let journal = crate::backups::journal_path(&ledgers.root().join("backups"), record.seq);
        drop(record);
        // The files LevelDB made are only known once it is done. What names the
        // store and its keys comes before them.
        let text = std::fs::read_to_string(&journal).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let made = |line: &&str| line.starts_with("{\"file\"") && !line.contains("CURRENT");
        let written = lines.iter().position(made).unwrap();
        let before = &lines[..written];
        assert!(before.iter().any(|l| l.contains("CURRENT")), "{before:?}");
        assert!(before.iter().any(|l| l.contains("storage")), "{before:?}");
        std::fs::write(&journal, before.join("\n") + "\n").unwrap();

        let host = crate::host::FakeHost::new();
        let (wiped, unreadable) = ledgers.sweep_expired(0, home.path(), &host);
        assert!(unreadable.is_empty(), "{unreadable:?}");
        assert_eq!(wiped.len(), 1);
        assert!(!profile.exists(), "{:?}", wiped[0].report);
    }

    /// A fresh destination (Chrome never launched) gets a new store, and a
    /// wipe removes the files the import created with it.
    #[test]
    fn local_storage_creates_the_store_for_a_never_launched_browser() {
        use cua_teleport_bundle::local_storage::{serialize, LocalStorageItem};
        let dest = tempfile::tempdir().unwrap();
        let json = serialize(&[LocalStorageItem {
            origin: "https://github.com".into(),
            key: "k".into(),
            value: "v".into(),
            key_raw: None,
            value_raw: None,
        }]);
        let bundle_bytes = bundle(
            "chrome",
            &[
                ("tabs.json", 0o644, b"[]"),
                (LOCAL_STORAGE_ENTRY, 0o600, &json),
            ],
        );
        let mut record = ImportRecord::default();
        ChromeImporter::new()
            .import_recorded(
                &mut Cursor::new(bundle_bytes),
                dest.path(),
                Platform::Linux,
                &mut record,
            )
            .unwrap();
        let store = dest
            .path()
            .join(".config/google-chrome/Default/Local Storage/leveldb");
        assert_eq!(cua_chromium_storage::read(&store).unwrap().len(), 1);
        let ledger = crate::ledger::Ledger::new("i2", "chrome", &record, 0, 1);
        let report = crate::ledger::wipe(&ledger, dest.path(), &crate::host::FakeHost::new());
        assert!(report.complete(), "{:?}", report.errors);
        assert!(!store.exists(), "the store the import created is gone");
    }
}
