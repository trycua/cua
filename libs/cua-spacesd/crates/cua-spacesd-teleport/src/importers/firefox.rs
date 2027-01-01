// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Firefox import: the profile lands as a dedicated `cua.default-release`
//! profile, `profiles.ini` is pointed at it, and a `user.js` is written that
//! suppresses the first-run / what's-new / default-browser onboarding and
//! restores the previous session — so a launch opens straight into the
//! logged-in tabs. The same `user.js` sets `network.proxy.type = 5` (use the
//! system proxy) so the guest-wide hotspot proxy, when enabled, covers
//! Firefox too.

use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use cua_teleport_bundle::bundle::{BundleReader, DEFAULT_MAX_TOTAL_BYTES};
use cua_teleport_bundle::layout::firefox::{
    default_profiles_ini, launch_program_for, root_for, within_profile, DEST_PROFILE, DISPLAY, ID,
    ONBOARDING_USER_JS, TABS_JSON,
};
use cua_teleport_bundle::{LaunchSpec, Platform, WindowRestore};

use super::{note_left_out, tab_urls, write_entry};
use crate::host::{default_host, HostEffects};
use crate::{ImportProvider, ImportRecord, Result};

/// The Firefox importer.
pub struct FirefoxImporter {
    max_total_bytes: u64,
    /// Stopping the running app goes through this.
    host: Arc<dyn HostEffects>,
}

impl Default for FirefoxImporter {
    fn default() -> Self {
        Self::new()
    }
}

impl FirefoxImporter {
    pub fn new() -> Self {
        Self {
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            host: default_host(),
        }
    }

    /// Act on `host` instead of [`default_host`].
    pub fn with_host(mut self, host: Arc<dyn HostEffects>) -> Self {
        self.host = host;
        self
    }
}

/// Whether `executable`, as `ps` names it, is Firefox.
fn is_firefox(platform: Platform, executable: &str) -> bool {
    match platform {
        Platform::MacOS => super::in_macos_bundle(executable, DISPLAY),
        Platform::Linux => ["firefox", "firefox-bin", "firefox-esr"].contains(&executable),
        Platform::Windows => false,
    }
}

impl ImportProvider for FirefoxImporter {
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
        // Open (and so size-check) the bundle before touching the running app.
        let mut reader = BundleReader::open_with_limit(bundle, self.max_total_bytes)?;
        // A running Firefox holds the profile's databases and its lock: it
        // would write its own session over the import as it exits, and the
        // launch below would be refused the profile.
        super::terminate_running(&*self.host, dest_home, &|p| {
            is_firefox(platform, p.executable)
        });

        let root = dest_home.join(root_for(platform));
        let profile_dir = root.join("Profiles").join(DEST_PROFILE);
        record.create_dir_all(&profile_dir)?;

        let mut tabs: Vec<String> = Vec::new();
        let (mut cookies, mut local_storage, mut logins) = (None, None, None);
        let mut left_out = 0;
        while let Some(entry) = reader.next_entry()? {
            // Items from the Keyvault go into the profile's own stores below.
            match entry.rel_path.as_str() {
                cua_teleport_bundle::cookies::COOKIES_ENTRY => {
                    cookies = Some(entry.bytes);
                    continue;
                }
                cua_teleport_bundle::local_storage::LOCAL_STORAGE_ENTRY => {
                    local_storage = Some(entry.bytes);
                    continue;
                }
                cua_teleport_bundle::logins::LOGINS_ENTRY => {
                    logins = Some(entry.bytes);
                    continue;
                }
                _ => {}
            }
            if entry.rel_path == TABS_JSON {
                tabs = tab_urls(&entry.bytes, record);
                continue;
            }
            // Firefox keeps its own key database (key4.db); a keychain entry
            // or anything that is not a session file of the profile is left out.
            match within_profile(&entry.rel_path) {
                Some(within) => write_entry(&profile_dir.join(within), &entry, record)?,
                None => left_out += 1,
            }
        }
        note_left_out(left_out, record);

        if let Some(b) = cookies {
            crate::firefox_items::install_cookies(
                &profile_dir,
                &cua_teleport_bundle::cookies::parse(&b),
                record,
            )?;
        }
        if let Some(b) = local_storage {
            crate::firefox_items::install_local_storage(
                &profile_dir,
                &cua_teleport_bundle::local_storage::parse(&b),
                record,
            )?;
        }
        if let Some(b) = logins {
            crate::firefox_items::install_logins(
                &profile_dir,
                &cua_teleport_bundle::logins::parse(&b),
                record,
            )?;
        }

        // Session-restore fallback: a running source Firefox keeps the live
        // session only in `sessionstore-backups/recovery.jsonlz4`, so seed the
        // top-level `sessionstore.jsonlz4` from it when it wasn't captured.
        let top_ss = profile_dir.join("sessionstore.jsonlz4");
        if record.guard(&top_ss)?.is_none_or(|meta| !meta.is_file()) {
            let recovery = profile_dir.join("sessionstore-backups/recovery.jsonlz4");
            if let Some(parent) = recovery.parent() {
                record.guard(parent)?;
            }
            if record.guard(&recovery)?.is_some_and(|meta| meta.is_file()) {
                let mut bytes = Vec::new();
                crate::backups::open_regular(&recovery)?.read_to_end(&mut bytes)?;
                record.write_file(&top_ss, 0o600, &bytes)?;
            }
        }

        // Onboarding-skip + proxy prefs, and make this the default profile so a
        // plain relaunch (Dock) also opens it.
        record.write_file(
            &profile_dir.join("user.js"),
            0o600,
            ONBOARDING_USER_JS.as_bytes(),
        )?;
        record.write_file(
            &root.join("profiles.ini"),
            0o600,
            default_profiles_ini().as_bytes(),
        )?;

        // Reopen the captured tabs deterministically as launch arguments (the
        // cookies/storage that landed above make them open logged-in), rather
        // than trusting Firefox's version-sensitive automatic session restore.
        let mut args = vec![
            "--profile".to_string(),
            profile_dir.to_string_lossy().into_owned(),
            "--no-remote".to_string(),
        ];
        args.extend(tabs.iter().cloned());

        Ok(LaunchSpec {
            program: launch_program_for(platform),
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

    fn firefox_bundle() -> Vec<u8> {
        bundle(
            "firefox",
            &[
                ("firefox/tabs.json", 0o644, br#"["https://mail.example/"]"#),
                ("firefox/cookies.sqlite", 0o600, b"SQLite format 3\0cookies"),
                ("firefox/key4.db", 0o600, b"SQLite format 3\0key"),
                (
                    "firefox/sessionstore-backups/recovery.jsonlz4",
                    0o600,
                    b"mozLz40\0recovery",
                ),
                (
                    "firefox/storage/default/https+++example.com/idb",
                    0o600,
                    b"idbdata",
                ),
            ],
        )
    }

    #[test]
    fn import_lands_macos_profile_and_skips_onboarding() {
        let dest = tempfile::tempdir().unwrap();
        let spec = FirefoxImporter::new()
            .import_to(
                &mut Cursor::new(firefox_bundle()),
                dest.path(),
                Platform::MacOS,
            )
            .unwrap();
        let prof = dest
            .path()
            .join("Library/Application Support/Firefox/Profiles")
            .join(DEST_PROFILE);
        assert_eq!(
            std::fs::read(prof.join("key4.db")).unwrap(),
            b"SQLite format 3\0key"
        );
        assert!(prof
            .join("storage/default/https+++example.com/idb")
            .is_file());
        // The recovery store seeded the top-level session store.
        assert_eq!(
            std::fs::read(prof.join("sessionstore.jsonlz4")).unwrap(),
            b"mozLz40\0recovery"
        );
        let user_js = std::fs::read_to_string(prof.join("user.js")).unwrap();
        assert!(user_js.contains("browser.aboutwelcome.enabled"));
        assert!(user_js.contains("\"browser.startup.page\", 3"));
        assert!(user_js.contains("network.proxy.type\", 5"));
        let ini = std::fs::read_to_string(
            dest.path()
                .join("Library/Application Support/Firefox/profiles.ini"),
        )
        .unwrap();
        assert!(ini.contains(&format!("Path=Profiles/{DEST_PROFILE}")));
        assert_eq!(
            spec.program,
            "/Applications/Firefox.app/Contents/MacOS/firefox"
        );
        assert!(spec.args.iter().any(|a| a.ends_with(DEST_PROFILE)));
        assert_eq!(spec.args.last().unwrap(), "https://mail.example/");
        assert!(!dest.path().join(".mozilla").exists());
    }

    #[test]
    fn import_uses_linux_layout_on_linux() {
        let dest = tempfile::tempdir().unwrap();
        let spec = FirefoxImporter::new()
            .import_to(
                &mut Cursor::new(firefox_bundle()),
                dest.path(),
                Platform::Linux,
            )
            .unwrap();
        assert!(dest
            .path()
            .join(".mozilla/firefox/Profiles")
            .join(DEST_PROFILE)
            .join("cookies.sqlite")
            .is_file());
        assert_eq!(spec.program, "firefox");
    }

    #[cfg(unix)]
    #[test]
    fn a_running_firefox_is_stopped_before_its_profile_is_replaced() {
        use crate::importers::fixtures::{host_running, kills};
        let mac = "/Applications/Firefox.app/Contents/MacOS/firefox";
        for (platform, running) in [
            (Platform::Linux, ["firefox", "firefox-notes", "firefox-esr"]),
            (Platform::MacOS, [mac, "firefox", mac]),
        ] {
            let dest = tempfile::tempdir().unwrap();
            let host = host_running(&running);
            FirefoxImporter::new()
                .with_host(host.clone())
                .import_to(&mut Cursor::new(firefox_bundle()), dest.path(), platform)
                .unwrap();
            assert_eq!(kills(&host), [["-TERM", "4001", "4003"]], "{platform:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn import_refuses_symlinked_recovery_session_store() {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret");
        std::fs::write(&secret, b"top-secret").unwrap();
        let plain = bundle("firefox", &[("firefox/prefs.js", 0o600, b"prefs")]);

        // Case 1: recovery.jsonlz4 itself is a symlink.
        let dest = tempfile::tempdir().unwrap();
        let prof = dest
            .path()
            .join(root_for(Platform::Linux))
            .join("Profiles")
            .join(DEST_PROFILE);
        let backups = prof.join("sessionstore-backups");
        std::fs::create_dir_all(&backups).unwrap();
        let recovery = backups.join("recovery.jsonlz4");
        symlink(&secret, &recovery).unwrap();

        let err = FirefoxImporter::new()
            .import_to(
                &mut Cursor::new(plain.clone()),
                dest.path(),
                Platform::Linux,
            )
            .unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");
        assert!(!prof.join("sessionstore.jsonlz4").exists());
        assert_eq!(std::fs::read_link(&recovery).unwrap(), secret);
        assert_eq!(std::fs::read(&secret).unwrap(), b"top-secret");

        // Case 2: sessionstore-backups directory is a symlink.
        let dest = tempfile::tempdir().unwrap();
        let prof = dest
            .path()
            .join(root_for(Platform::Linux))
            .join("Profiles")
            .join(DEST_PROFILE);
        std::fs::create_dir_all(&prof).unwrap();
        let linked_dir = outside.path().join("linked-backups");
        std::fs::create_dir_all(&linked_dir).unwrap();
        std::fs::write(linked_dir.join("recovery.jsonlz4"), b"top-secret").unwrap();
        symlink(&linked_dir, prof.join("sessionstore-backups")).unwrap();

        let err = FirefoxImporter::new()
            .import_to(&mut Cursor::new(plain), dest.path(), Platform::Linux)
            .unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");
        assert!(!prof.join("sessionstore.jsonlz4").exists());
    }
}
