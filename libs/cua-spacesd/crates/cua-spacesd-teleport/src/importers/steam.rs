// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Steam import: the login files and Steam Guard sentries land in the
//! destination platform's Steam root (on Linux the auto-login account beside
//! it), so Steam auto-logs-in on launch.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cua_teleport_bundle::bundle::{BundleReader, DEFAULT_MAX_TOTAL_BYTES};
use cua_teleport_bundle::layout::steam::{launch_spec_for, remap, root_for, DISPLAY, ID};
use cua_teleport_bundle::{LaunchSpec, Platform};

use super::{note_left_out, write_entry};
use crate::host::{default_host, HostEffects};
use crate::{ImportProvider, ImportRecord, Result};

/// The Steam importer.
pub struct SteamImporter {
    max_total_bytes: u64,
    /// Stopping the running app goes through this.
    host: Arc<dyn HostEffects>,
}

impl Default for SteamImporter {
    fn default() -> Self {
        Self::new()
    }
}

impl SteamImporter {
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

/// Steam's directory `rel` under `dest_home`. On Linux a Steam that ran once
/// makes `~/.steam/steam` a symlink to its real directory; that directory is
/// used when it is in the home too, since imports never write through a symlink.
fn steam_dir(dest_home: &Path, rel: &Path) -> PathBuf {
    let dir = dest_home.join(rel);
    let real = || {
        let home = dest_home.canonicalize().ok()?;
        let real = dir.canonicalize().ok()?;
        let within = real.strip_prefix(home).ok()?;
        (!within.as_os_str().is_empty()).then(|| dest_home.join(within))
    };
    real().unwrap_or(dir)
}

/// Whether `executable`, as `ps` names it, is Steam. On macOS it runs from the
/// copy of itself that it keeps in its root.
fn is_steam(platform: Platform, executable: &str) -> bool {
    match platform {
        Platform::MacOS => {
            super::in_macos_bundle(executable, DISPLAY)
                || executable.contains("/Steam.AppBundle/Steam/Contents/MacOS/")
        }
        Platform::Linux => executable == "steam",
        Platform::Windows => false,
    }
}

impl ImportProvider for SteamImporter {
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
        // A running Steam writes its own login files as it exits, and the
        // launch below only brings it to the front.
        super::terminate_running(&*self.host, dest_home, &|p| {
            is_steam(platform, p.executable)
        });
        let root = Path::new(root_for(platform));
        record.create_dir_all(&steam_dir(dest_home, root))?;
        let mut left_out = 0;
        while let Some(entry) = reader.next_entry()? {
            let Some(rel) = remap(&entry.rel_path, platform) else {
                left_out += 1;
                continue;
            };
            // In the root, or on Linux beside it: where the link is, not where
            // it leads.
            let rel = Path::new(&rel);
            let dir = if rel.starts_with(root) {
                root
            } else {
                rel.parent().unwrap_or(root)
            };
            if let Ok(within) = rel.strip_prefix(dir) {
                write_entry(&steam_dir(dest_home, dir).join(within), &entry, record)?;
            }
        }
        note_left_out(left_out, record);
        Ok(launch_spec_for(platform))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::importers::fixtures::bundle;
    use std::io::Cursor;

    #[test]
    fn import_lands_macos_and_launches() {
        let bytes = bundle(
            "steam",
            &[
                ("steam/config/config.vdf", 0o600, b"cfg"),
                ("steam/config/loginusers.vdf", 0o600, b"users"),
                ("steam/registry.vdf", 0o600, b"reg"),
                ("steam/ssfn1234567890", 0o600, b"sentry"),
            ],
        );
        let dest = tempfile::tempdir().unwrap();
        let spec = SteamImporter::new()
            .import_to(&mut Cursor::new(bytes), dest.path(), Platform::MacOS)
            .unwrap();
        let sroot = dest.path().join("Library/Application Support/Steam");
        assert!(sroot.join("config/config.vdf").is_file());
        assert!(sroot.join("config/loginusers.vdf").is_file());
        assert!(sroot.join("registry.vdf").is_file());
        assert!(sroot.join("ssfn1234567890").is_file());
        assert_eq!(spec.program, "open");
        assert_eq!(spec.args, vec!["-a".to_string(), "Steam".to_string()]);
    }

    #[test]
    fn import_uses_the_linux_steam_root() {
        let bytes = bundle(
            "steam",
            &[
                ("steam/registry.vdf", 0o600, b"reg"),
                ("steam/config/config.vdf", 0o600, b"cfg"),
            ],
        );
        let dest = tempfile::tempdir().unwrap();
        let spec = SteamImporter::new()
            .import_to(&mut Cursor::new(bytes), dest.path(), Platform::Linux)
            .unwrap();
        // Linux Steam reads the auto-login account beside its root.
        assert!(dest.path().join(".steam/registry.vdf").is_file());
        assert!(!dest.path().join(".steam/steam/registry.vdf").exists());
        assert!(dest.path().join(".steam/steam/config/config.vdf").is_file());
        assert_eq!(spec.program, "steam");
    }

    #[cfg(unix)]
    #[test]
    fn a_running_steam_is_stopped_before_its_login_is_replaced() {
        use crate::importers::fixtures::{host_running, kills};
        let app = "/Applications/Steam.app/Contents/MacOS/steam_osx";
        let copy = "/home/me/Library/Application Support/Steam/Steam.AppBundle/Steam/Contents/MacOS/steam_osx";
        for (platform, running) in [
            (Platform::Linux, ["steam", "steam-notes", "steam"]),
            (Platform::MacOS, [app, "steam", copy]),
        ] {
            let bytes = bundle("steam", &[("steam/registry.vdf", 0o600, b"reg")]);
            let dest = tempfile::tempdir().unwrap();
            let host = host_running(&running);
            SteamImporter::new()
                .with_host(host.clone())
                .import_to(&mut Cursor::new(bytes), dest.path(), platform)
                .unwrap();
            assert_eq!(kills(&host), [["-TERM", "4001", "4003"]], "{platform:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_linux_steam_that_ran_once_is_reached_without_its_symlink() {
        let bytes = bundle(
            "steam",
            &[
                ("steam/registry.vdf", 0o600, b"reg"),
                ("steam/config/config.vdf", 0o600, b"cfg"),
            ],
        );
        let dest = tempfile::tempdir().unwrap();
        let real = dest.path().join(".local/share/Steam");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::create_dir(dest.path().join(".steam")).unwrap();
        std::os::unix::fs::symlink(&real, dest.path().join(".steam/steam")).unwrap();
        let mut record = ImportRecord::default();
        SteamImporter::new()
            .import_recorded(
                &mut Cursor::new(bytes),
                dest.path(),
                Platform::Linux,
                &mut record,
            )
            .unwrap();
        let config = real.join("config/config.vdf");
        assert!(config.is_file() && record.wrote(&config));
        // Beside the link, not beside the directory it leads to.
        let registry = dest.path().join(".steam/registry.vdf");
        assert!(registry.is_file() && record.wrote(&registry));
        assert!(!real.join("registry.vdf").exists());
    }
}
