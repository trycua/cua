// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! WhatsApp (macOS) import: every App Group / container root lands back at
//! its home-relative location.

use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use cua_teleport_bundle::bundle::{BundleReader, DEFAULT_MAX_TOTAL_BYTES};
use cua_teleport_bundle::layout::whatsapp::{launch_spec, remap, DISPLAY, ID};
use cua_teleport_bundle::{LaunchSpec, Platform};

use super::{note_left_out, write_entry};
use crate::host::{default_host, HostEffects};
use crate::{ImportProvider, ImportRecord, Result};

/// The WhatsApp importer.
pub struct WhatsAppImporter {
    max_total_bytes: u64,
    /// Stopping the running app goes through this.
    host: Arc<dyn HostEffects>,
}

impl Default for WhatsAppImporter {
    fn default() -> Self {
        Self::new()
    }
}

impl WhatsAppImporter {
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

/// Whether `executable`, as `ps` names it, is WhatsApp. The bundle's name can
/// start with an invisible direction mark, so only its end is compared.
fn is_whatsapp(platform: Platform, executable: &str) -> bool {
    platform == Platform::MacOS && executable.ends_with("WhatsApp.app/Contents/MacOS/WhatsApp")
}

impl ImportProvider for WhatsAppImporter {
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
        // A running WhatsApp has the databases open that are replaced here,
        // and the launch below only brings it to the front.
        super::terminate_running(&*self.host, dest_home, &|p| {
            is_whatsapp(platform, p.executable)
        });
        let mut left_out = 0;
        while let Some(entry) = reader.next_entry()? {
            match remap(&entry.rel_path) {
                Some(rel) => write_entry(&dest_home.join(rel), &entry, record)?,
                None => left_out += 1,
            }
        }
        note_left_out(left_out, record);
        Ok(launch_spec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::importers::fixtures::bundle;
    use std::io::Cursor;

    #[cfg(unix)]
    #[test]
    fn a_running_whatsapp_is_stopped_before_its_data_is_replaced() {
        use crate::importers::fixtures::{host_running, kills};
        let host = host_running(&[
            "/Applications/WhatsApp.app/Contents/MacOS/WhatsApp",
            "/usr/bin/vim",
            "/Applications/\u{200e}WhatsApp.app/Contents/MacOS/WhatsApp",
        ]);
        let bytes = bundle("whatsapp", &[("container/app.state", 0o600, b"appstate")]);
        let dest = tempfile::tempdir().unwrap();
        WhatsAppImporter::new()
            .with_host(host.clone())
            .import_to(&mut Cursor::new(bytes), dest.path(), Platform::MacOS)
            .unwrap();
        assert_eq!(kills(&host), [["-TERM", "4001", "4003"]]);
    }

    #[test]
    fn import_restores_all_roots() {
        let bytes = bundle(
            "whatsapp",
            &[
                (
                    "group-shared/ChatStorage/db.sqlite",
                    0o600,
                    b"session+chats",
                ),
                ("group-private/state.plist", 0o600, b"companion"),
                ("container/app.state", 0o600, b"appstate"),
                ("unknown/ignored", 0o600, b"x"),
            ],
        );
        let dest = tempfile::tempdir().unwrap();
        let spec = WhatsAppImporter::new()
            .import_to(&mut Cursor::new(bytes), dest.path(), Platform::MacOS)
            .unwrap();
        assert_eq!(
            std::fs::read(dest.path().join(
                "Library/Group Containers/group.net.whatsapp.WhatsApp.shared/ChatStorage/db.sqlite"
            ))
            .unwrap(),
            b"session+chats"
        );
        assert!(dest
            .path()
            .join("Library/Group Containers/group.net.whatsapp.WhatsApp.private/state.plist")
            .is_file());
        assert!(dest
            .path()
            .join("Library/Containers/net.whatsapp.WhatsApp/Data/Library/Application Support/net.whatsapp.WhatsApp/app.state")
            .is_file());
        assert!(!dest.path().join("unknown").exists());
        assert_eq!(spec.program, "open");
        assert_eq!(spec.args, vec!["-a".to_string(), "WhatsApp".to_string()]);
    }
}
