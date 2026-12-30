//! Lume VMs the SDK created.
//!
//! Lume keeps every VM in its own store (`~/.lume` by default), next to VMs
//! the user made with `lume` directly. The SDK records each VM it creates
//! (pulled bases, clones, Linux disk VMs, forks) as
//! `$CUA_HOME/vmm/lume/owned/<name>.json`, so `cua cache` can report them
//! and the cache garbage collection only ever removes VMs the SDK made. The
//! file's mtime is the VM's last use.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

/// Why the SDK created a VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnedKind {
    /// A pulled image (`cua-base-<sha12>`), the clone source of sandboxes.
    Base,
    /// A sandbox.
    Instance,
    /// A stopped-state checkpoint or fork.
    Checkpoint,
}

/// One recorded VM.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnedVm {
    /// VM name.
    pub name: String,
    /// Kind.
    pub kind: OwnedKind,
    /// Image reference (bases) or clone source.
    #[serde(default)]
    pub source: Option<String>,
    /// Unix seconds of creation.
    pub created_at: u64,
    /// Create attempt id (`ai.cua.create`) that created or claimed this VM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_id: Option<String>,
    /// Last use (the record's mtime); filled in on read.
    #[serde(skip)]
    pub last_used: Option<SystemTime>,
}

/// The ownership records.
#[derive(Clone, Debug)]
pub struct OwnedVms {
    dir: PathBuf,
}

impl Default for OwnedVms {
    fn default() -> Self {
        Self::new(
            crate::host::cua_home()
                .join("vmm")
                .join("lume")
                .join("owned"),
        )
    }
}

impl OwnedVms {
    /// Records in `dir`.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.json"))
    }

    /// Records `name` as created by the SDK.
    pub fn mark(&self, name: &str, kind: OwnedKind, source: Option<&str>) {
        self.mark_with_create(name, kind, source, None);
    }

    /// Records `name` as created by the SDK for `create_id` (if given).
    pub fn mark_with_create(
        &self,
        name: &str,
        kind: OwnedKind,
        source: Option<&str>,
        create_id: Option<&str>,
    ) {
        let rec = OwnedVm {
            name: name.into(),
            kind,
            source: source.map(str::to_string),
            created_at: crate::host::now_secs(),
            create_id: create_id.filter(|id| !id.is_empty()).map(str::to_string),
            last_used: None,
        };
        let res = std::fs::create_dir_all(&self.dir).and_then(|()| {
            let data = serde_json::to_vec_pretty(&rec)?;
            crate::host::write_atomic(&self.file(name), &data)
        });
        if let Err(e) = res {
            // Without its record the SDK will not touch the VM again.
            tracing::warn!(vm = name, error = %e, "could not record the lume VM");
        }
    }

    /// The create attempt id recorded for exactly `name` (as in
    /// [`Self::owns`]), if any.
    pub fn create_id(&self, name: &str) -> Option<String> {
        self.get(name)
            .filter(|r| r.name == name)?
            .create_id
            .filter(|id| !id.is_empty())
    }

    /// Whether the SDK created `name`: a readable record of exactly that
    /// name. (Names differing in case share a file on macOS.)
    pub fn owns(&self, name: &str) -> bool {
        crate::types::validate_name(name).is_ok() && self.get(name).is_some_and(|r| r.name == name)
    }

    /// Marks `name` as used now (no-op when not recorded).
    pub fn touch(&self, name: &str) {
        let f = self.file(name);
        if f.exists() {
            crate::disk::mark_used(&f);
        }
    }

    /// Forgets `name` (after deleting the VM).
    pub fn forget(&self, name: &str) {
        let _ = std::fs::remove_file(self.file(name));
    }

    /// One record.
    pub fn get(&self, name: &str) -> Option<OwnedVm> {
        let f = self.file(name);
        let mut r: OwnedVm = serde_json::from_slice(&std::fs::read(&f).ok()?).ok()?;
        r.last_used = crate::disk::last_used(&f);
        Some(r)
    }

    /// Every record.
    pub fn list(&self) -> Vec<OwnedVm> {
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return vec![];
        };
        let mut v: Vec<OwnedVm> = rd
            .flatten()
            .filter_map(|e| {
                let name = e
                    .file_name()
                    .to_string_lossy()
                    .strip_suffix(".json")?
                    .to_string();
                self.get(&name)
            })
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mark_touch_forget() {
        let d = tempfile::tempdir().unwrap();
        let o = OwnedVms::new(d.path());
        assert!(!o.owns("cua-base-abc"));
        o.mark(
            "cua-base-abc",
            OwnedKind::Base,
            Some("ghcr.io/trycua/macos:26"),
        );
        o.mark("box", OwnedKind::Instance, Some("cua-base-abc"));
        assert!(o.owns("box"));
        assert!(!o.owns("../box"));
        std::fs::write(d.path().join("torn.json"), b"{").unwrap();
        assert!(!o.owns("torn"));
        std::fs::copy(d.path().join("box.json"), d.path().join("other.json")).unwrap();
        assert!(!o.owns("other"), "a record names its own VM only");
        std::fs::remove_file(d.path().join("torn.json")).unwrap();
        std::fs::remove_file(d.path().join("other.json")).unwrap();
        // As a case-insensitive disk answers for "BOX".
        o.mark_with_create("box", OwnedKind::Instance, None, Some("cid-0"));
        std::fs::copy(d.path().join("box.json"), d.path().join("alias.json")).unwrap();
        assert_eq!(o.create_id("alias"), None);
        std::fs::remove_file(d.path().join("alias.json")).unwrap();
        o.mark_with_create(
            "box",
            OwnedKind::Instance,
            Some("cua-base-abc"),
            Some("cid-1"),
        );
        assert_eq!(o.create_id("box").as_deref(), Some("cid-1"));
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 2);
        let l = o.list();
        assert_eq!(l.len(), 2);
        assert_eq!(l[1].kind, OwnedKind::Base);
        o.touch("box");
        o.forget("box");
        assert_eq!(o.list().len(), 1);
    }
}
