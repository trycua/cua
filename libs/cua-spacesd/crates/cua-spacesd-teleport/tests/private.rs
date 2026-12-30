// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What an import writes is somebody's signed-in session: nobody else may read
//! it, its content never becomes a command, and a wipe leaves nothing of it.
//!
//! Hermetic like `import.rs`: a [`FakeHost`] and temp directories only.

use std::path::Path;
use std::sync::Arc;

use cua_spacesd_teleport::bundle::BundleWriter;
use cua_spacesd_teleport::importers::{chrome::ChromeImporter, firefox::FirefoxImporter};
use cua_spacesd_teleport::layout::firefox::{root_for, DEST_PROFILE};
use cua_spacesd_teleport::{
    Delivery, FakeHost, ImportProvider, LedgerStore, Platform, Receiver, TransferScope,
};
use cua_teleport_bundle::cookies::CookieItem;

const COOKIE: &str = "plaintext-session-value";

fn bundle(provider: &str, entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
    let mut writer = BundleWriter::new(Vec::new(), provider, provider, TransferScope::FullProfile);
    for (path, mode, bytes) in entries {
        writer.add_bytes(*path, *mode, bytes).unwrap();
    }
    writer.finish().unwrap()
}

/// One cookie, whose value is [`COOKIE`].
fn cookies() -> Vec<u8> {
    cua_teleport_bundle::cookies::serialize(&[CookieItem {
        host_key: ".github.com".into(),
        name: "user_session".into(),
        value: COOKIE.as_bytes().to_vec(),
        path: "/".into(),
        expires_utc: 0,
        is_secure: true,
        is_httponly: true,
        samesite: 1,
        extra: Default::default(),
    }])
}

fn holds(path: &Path, text: &str) -> bool {
    let raw = std::fs::read(path).unwrap();
    raw.windows(text.len()).any(|w| w == text.as_bytes())
}

/// Everything under `dir` that its group or others have any access to.
#[cfg(unix)]
fn open_to_others(dir: &Path) -> Vec<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let meta = std::fs::symlink_metadata(&path).unwrap();
        if meta.permissions().mode() & 0o077 != 0 {
            found.push(path.clone());
        }
        if meta.is_dir() {
            found.extend(open_to_others(&path));
        }
    }
    found
}

#[cfg(unix)]
#[test]
fn an_imported_session_is_for_its_owner_only() {
    use cua_spacesd_teleport::HostOutput;
    use cua_teleport_bundle::local_storage::{serialize, LocalStorageItem};
    let storage = serialize(&[LocalStorageItem {
        origin: "https://app.example".into(),
        key: "token".into(),
        value: "v".into(),
        key_raw: None,
        value_raw: None,
    }]);
    for (provider, file) in [
        ("firefox", "firefox/prefs.js"),
        ("chrome", ".config/google-chrome/Default/Web Data"),
        ("slack", "electron/Preferences"),
    ] {
        let bytes = bundle(
            provider,
            &[
                (file, 0o666, b"secret"),
                ("cookies.json", 0o600, &cookies()),
                ("localstorage.json", 0o600, &storage),
            ],
        );
        let home = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        // Every Keychain command (macOS) succeeds; no app is running.
        let host =
            FakeHost::new()
                .with_home(home.path())
                .with_responder(|c| match c.program.as_str() {
                    "pgrep" => Ok(HostOutput::failed()),
                    _ => Ok(HostOutput::ok("")),
                });
        let receiver = Receiver::with_host(home.path().to_path_buf(), Arc::new(host));
        let delivery = Delivery {
            ledgers: &LedgerStore::new(state.path()),
            import_id: "i",
            expires_at_ms: 0,
        };
        receiver
            .import_bytes(&bytes, provider, false, &delivery)
            .unwrap();
        let mut open = open_to_others(home.path());
        // The note that a signed-in browser is there holds no secret.
        open.retain(|p| !p.starts_with(home.path().join(".cua")));
        // LevelDB creates its own files, in a directory only the owner enters.
        open.retain(|p| !p.parent().unwrap().ends_with("Local Storage/leveldb"));
        assert!(open.is_empty(), "{provider}: {open:#?}");
    }
}

/// A browser takes an argument that is not a URL as an option, and some of
/// those run programs.
#[test]
fn a_tab_list_cannot_pass_options_to_the_browser() {
    let tabs = br#"["--gpu-launcher=/bin/sh", "https://a.example/", "-P"]"#;
    let chrome = ChromeImporter::new().with_host(Arc::new(FakeHost::new()));
    let firefox = FirefoxImporter::new().with_host(Arc::new(FakeHost::new()));
    let importers: [(&dyn ImportProvider, &str); 2] =
        [(&chrome, "tabs.json"), (&firefox, "firefox/tabs.json")];
    for (importer, entry) in importers {
        let home = tempfile::tempdir().unwrap();
        let bytes = bundle(importer.id(), &[(entry, 0o600, tabs)]);
        let spec = importer
            .import_to(&mut &bytes[..], home.path(), Platform::Linux)
            .unwrap();
        assert_eq!(spec.restore_windows[0].urls, ["https://a.example/"]);
        assert_eq!(spec.args.last().unwrap(), "https://a.example/");
        let passed = |option: &str| spec.args.iter().any(|a| a == option);
        assert!(!passed("--gpu-launcher=/bin/sh") && !passed("-P"));
    }
}

/// SQLite leaves the content of a deleted row in the file unless told not to.
#[test]
fn a_wiped_cookie_cannot_be_read_back_from_the_database() {
    let home = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let root = home.path().join(root_for(Platform::current()));
    let profile = root.join("Profiles").join(DEST_PROFILE);
    std::fs::create_dir_all(&profile).unwrap();
    let db = profile.join("cookies.sqlite");
    // The user's own, so a wipe keeps the file.
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch("CREATE TABLE mine (x); INSERT INTO mine VALUES ('keep-me');")
        .unwrap();
    drop(conn);
    let host = Arc::new(FakeHost::new());
    let receiver = Receiver::with_host(home.path().to_path_buf(), host.clone());
    let ledgers = LedgerStore::new(state.path());
    let delivery = Delivery {
        ledgers: &ledgers,
        import_id: "i",
        expires_at_ms: 0,
    };
    let bytes = bundle("firefox", &[("cookies.json", 0o600, &cookies())]);
    receiver.import_bytes(&bytes, "", false, &delivery).unwrap();
    assert!(holds(&db, COOKIE));
    let report = ledgers.wipe_and_forget("i", home.path(), &*host).unwrap();
    assert_eq!(report.unwrap().cookie_rows_removed, 1);
    assert!(holds(&db, "keep-me"));
    assert!(!holds(&db, COOKIE), "the value is still in the file");
}

/// Whatever paths a bundle names, of whichever app: only files of that app's
/// session land, and the import says that the others were left out.
#[test]
fn a_bundle_cannot_write_outside_its_apps_session() {
    use cua_spacesd_teleport::layout::PROVIDER_IDS;
    let hostile = [
        ".bashrc",
        ".ssh/authorized_keys",
        "other/file",
        "home/.bashrc",
        "home/.ssh/authorized_keys",
        "home/.plastic4/other.conf",
        "home/Library/LaunchAgents/x.plist",
        "electron/User/settings.json",
        "steam/steam.sh",
        "steam/ssfn1/x",
        "firefox/pkcs11.txt",
        "claude/settings.json",
        "container",
        ".config/autostart/x.desktop",
        ".config/google-chrome/Local State",
        ".config/google-chrome/Default/Extensions/x/background.js",
    ];
    let mut landed = Vec::new();
    let mut silent = Vec::new();
    for id in PROVIDER_IDS {
        let home = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let host = Arc::new(FakeHost::new());
        let receiver = Receiver::with_host(home.path().to_path_buf(), host);
        let delivery = Delivery {
            ledgers: &LedgerStore::new(state.path()),
            import_id: "i",
            expires_at_ms: 0,
        };
        let bytes = bundle(id, &hostile.map(|path| (path, 0o755, &b"HOSTILE"[..])));
        let outcome = receiver.import_bytes(&bytes, "", false, &delivery).unwrap();
        for path in holding(home.path(), b"HOSTILE") {
            landed.push((id, path.strip_prefix(home.path()).unwrap().to_path_buf()));
        }
        let said = format!("{} files were left out", hostile.len());
        if !outcome.notices.iter().any(|n| n.starts_with(&said)) {
            silent.push((id, outcome.notices));
        }
    }
    assert!(landed.is_empty(), "{landed:#?}");
    assert!(silent.is_empty(), "{silent:#?}");
}

/// The files under `dir` with exactly this content.
fn holding(dir: &Path, content: &[u8]) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(holding(&path, content));
        } else if std::fs::read(&path).unwrap() == content {
            found.push(path);
        }
    }
    found
}
