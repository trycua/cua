//! Which Spaces may make child Spaces of their own.
//!
//! The setting is the owner's (`SetSpaceChildren`, `cua spaces children`,
//! `create --children`), and an agent run turns it on for its Space. The
//! cua daemon of the machine that runs the Space keeps the Space's spawn
//! channel while it is on. Kept in `<home>/spawn/enabled.json` with each
//! Space's creation time, so a Space deleted and made again under the same
//! name starts with it off.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::Spaces;

/// The file, in the Spaces home.
pub const ENABLED_FILE: &str = "spawn/enabled.json";

/// Woken when a Space's setting changes (the daemon's channel loop waits on
/// it).
pub static CHANGED: tokio::sync::Notify = tokio::sync::Notify::const_new();

#[derive(Serialize, Deserialize, Default)]
struct File {
    #[serde(default)]
    spaces: BTreeMap<String, u64>,
}

fn path(home: &Path) -> PathBuf {
    home.join(ENABLED_FILE)
}

fn load(home: &Path) -> BTreeMap<String, u64> {
    std::fs::read(path(home))
        .ok()
        .and_then(|b| serde_json::from_slice::<File>(&b).ok())
        .unwrap_or_default()
        .spaces
}

/// Changes the saved settings as they are now, one change at a time across
/// this home's processes (the daemon, the app, an SDK). `change` says whether
/// it changed anything. A file that can't be read is an error, never "none":
/// saving over it would turn every other Space's setting off.
fn update(
    home: &Path,
    change: impl FnOnce(&mut BTreeMap<String, u64>) -> bool,
) -> crate::Result<()> {
    let p = path(home);
    let _lock = crate::state_file::lock(&p)?;
    let mut spaces = crate::state_file::read::<File>(&p)?
        .unwrap_or_default()
        .spaces;
    if change(&mut spaces) {
        save(home, &spaces)?;
    }
    Ok(())
}

fn save(home: &Path, spaces: &BTreeMap<String, u64>) -> std::io::Result<()> {
    let p = path(home);
    let tmp = p.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(
        &tmp,
        serde_json::to_vec_pretty(&File {
            spaces: spaces.clone(),
        })
        .unwrap_or_default(),
    )?;
    std::fs::rename(&tmp, &p)
}

impl Spaces {
    fn created_at(&self, id: &str) -> u64 {
        let from_meta = self
            .registry()
            .meta(id)
            .map(|m| m.created_at_unix)
            .unwrap_or(0);
        if from_meta > 0 {
            return from_meta;
        }
        if let Ok(crate::SpaceId::Local { name }) = crate::SpaceId::parse(id)
            && let Some(state) = self.local_sandbox_state(&name)
        {
            return Self::parse_local_created_at(&state.created_at)
                .and_then(Self::system_time_unix_secs)
                .unwrap_or(0);
        }
        0
    }

    /// Turns child Spaces on or off for registered Space `id`.
    pub fn set_children(&self, id: &str, on: bool) -> crate::Result<()> {
        let at = self.created_at(id);
        update(self.home_dir(), |all| {
            if on {
                all.insert(id.to_owned(), at) != Some(at)
            } else {
                all.remove(id).is_some()
            }
        })?;
        CHANGED.notify_waiters();
        Ok(())
    }

    /// Whether `id` (this very Space, not an earlier one of the same name)
    /// may make children.
    pub fn children_on(&self, id: &str) -> bool {
        load(self.home_dir())
            .get(id)
            .is_some_and(|at| *at == self.created_at(id))
    }

    /// Every Space with children on.
    pub fn children_enabled(&self) -> Vec<String> {
        load(self.home_dir())
            .into_iter()
            .filter(|(id, at)| *at == self.created_at(id))
            .map(|(id, _)| id)
            .collect()
    }

    /// Drops the settings of Spaces that are no longer registered.
    pub fn forget_children_of_gone(&self, registered: &std::collections::BTreeSet<String>) {
        if load(self.home_dir())
            .keys()
            .all(|id| registered.contains(id))
        {
            return;
        }
        let r = update(self.home_dir(), |all| {
            let before = all.len();
            all.retain(|id, _| registered.contains(id));
            all.len() != before
        });
        if let Err(e) = r {
            tracing::warn!(error = %e, "the child settings of deleted Spaces were kept");
        }
    }
}
