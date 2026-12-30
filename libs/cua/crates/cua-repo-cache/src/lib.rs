//! The repo cache: public git repositories mirrored on this machine's disk by
//! the cua daemon, so a repeat `git clone <url>` inside a Space does not
//! download the repository again. The agent's command never changes.
//!
//! How it works:
//!
//! - The daemon sees a `git clone <https url>` (a command it runs or relays,
//!   or one reported by a Space's helper), asks the remote for its refs with
//!   no credentials at all, and, when that works, keeps a bare **mirror** of
//!   the repository under `$CUA_HOME/repo-cache`: filled by one normal clone,
//!   verified (`git fsck` connectivity and each pack's trailer), then
//!   refreshed in the background. Repositories that need a credential, hosts
//!   on a private network, and anything else that is not plainly public are
//!   never cached.
//! - The directory is mounted **read-only** into container Spaces at
//!   [`GUEST_ROOT`] (the same host-directory mount a Space gets for any
//!   mount). A system git config in it rewrites a mirrored repository's URL to
//!   a small remote helper ([`shim::HELPER`]) that the daemon installs next
//!   to the Space's git. The helper makes the clone's objects come from the
//!   mirror and asks the remote itself for the tip, so a clone is never
//!   older than the remote; it copies the mirror's packs into the clone, so
//!   the clone never depends on the mirror; and any failure runs the plain
//!   `git remote-https` instead.
//! - Only this crate writes to the directory. It is a directory of its own,
//!   apart from the tool caches that cluster jobs write to (`job-cache`), and
//!   no Space, job or runtime VM ever gets it writable. The daemon's own git
//!   runs still take nothing from a mirror but its objects and refs: see
//!   [`git::in_mirror`].
//! - The cache is bounded ([`Config::cap_bytes`], default the smaller of 5 GB
//!   and a tenth of the free disk), evicts the least recently used mirror
//!   first, can be turned off and cleared.
//!
//! Counters only ([`Status`], and `cua_repo_cache` telemetry with fixed
//! words): never a URL, a repository name or a path.

mod fill;
mod git;
pub mod shim;
mod stats;
mod store;
#[cfg(all(test, unix))]
mod tests;
pub mod url;

pub use fill::{Outcome, Reason};
pub use store::{Entry, Pack};
pub use url::RepoUrl;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// The cache's directory in the cua home.
pub const DIR_NAME: &str = "repo-cache";

/// Where a Space sees the cache.
pub const GUEST_ROOT: &str = "/cua/repo-cache";

/// The size cap when nothing sets one, at most (it is also at most a tenth
/// of the free disk, see [`RepoCache::cap_bytes`]).
pub const DEFAULT_CAP_BYTES: u64 = 5 << 30;

/// How long a mirror stays untouched by automatic eviction after it was
/// used: a clone that has just started may still be reading it.
pub const EVICTION_GRACE: Duration = Duration::from_secs(120);

/// The settings of the cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// The cache is on (default).
    pub enabled: bool,
    /// The total size it may use; `None`: the default
    /// (see [`RepoCache::cap_bytes`]).
    pub cap_bytes: Option<u64>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            cap_bytes: None,
        }
    }
}

/// What Settings shows.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Status {
    /// The cache is on.
    pub enabled: bool,
    /// Repositories held.
    pub repos: u32,
    /// What they take on disk.
    pub bytes: u64,
    /// The cap in force.
    pub cap_bytes: u64,
    /// Clones served from a mirror in the last week.
    pub hits: u32,
    /// Clones that went the normal way in the last week (no mirror yet, or
    /// one that could not be used).
    pub misses: u32,
    /// Seconds those hits saved.
    pub seconds_saved: u64,
    /// Bytes they did not download.
    pub bytes_saved: u64,
}

/// `bytes` in words: `0 MB`, `340 MB`, `1.2 GB` (powers of 1024).
pub fn size_words(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        let g = b / GB;
        if g >= 10.0 || (g - g.round()).abs() < 0.05 {
            format!("{} GB", g.round() as u64)
        } else {
            format!("{g:.1} GB")
        }
    } else {
        format!("{} MB", (b / MB).round() as u64)
    }
}

/// `seconds` in words: `20 seconds`, `about 2 minutes`, `about 3 hours`.
pub fn time_words(seconds: u64) -> String {
    match seconds {
        0..=59 => format!("{seconds} second{}", if seconds == 1 { "" } else { "s" }),
        60..=5399 => {
            let m = (seconds as f64 / 60.0).round() as u64;
            format!("about {m} minute{}", if m == 1 { "" } else { "s" })
        }
        _ => {
            let h = (seconds as f64 / 3600.0).round() as u64;
            format!("about {h} hour{}", if h == 1 { "" } else { "s" })
        }
    }
}

impl Status {
    /// What is held, in plain words: `Repos: 3, 1.2 GB of 5 GB`.
    pub fn size_line(&self) -> String {
        format!(
            "Repos: {}, {} of {}",
            self.repos,
            size_words(self.bytes),
            size_words(self.cap_bytes)
        )
    }

    /// What the last week saved, in plain words. Empty until a clone was
    /// seen.
    pub fn week_line(&self) -> String {
        let total = self.hits + self.misses;
        if total == 0 {
            return "No clones yet this week".to_string();
        }
        let pct = (f64::from(self.hits) * 100.0 / f64::from(total)).round() as u32;
        if self.hits == 0 {
            return format!(
                "Last week: {total} clone{} downloaded, none from the cache yet",
                if total == 1 { "" } else { "s" }
            );
        }
        format!(
            "Last week: {pct}% of clones came from the cache, {} saved",
            time_words(self.seconds_saved)
        )
    }
}

/// The cache of one machine: a directory and its settings. Cheap to make;
/// what is shared between calls (one fill at a time, which repositories
/// were just found private) is process-wide.
#[derive(Clone, Debug)]
pub struct RepoCache {
    root: PathBuf,
    /// Where an older version kept the cache (see [`store::retire_legacy`]).
    legacy: Option<PathBuf>,
    cfg: Config,
    pub(crate) policy: Policy,
}

/// Which protocols the daemon's own git runs may use and whether the host
/// must be public.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Policy {
    pub allow: &'static str,
    pub check_host: bool,
    /// The free bytes of the disk a path is on.
    pub free_bytes: fn(&Path) -> Option<u64>,
}

pub(crate) const STRICT: Policy = Policy {
    allow: "https",
    check_host: true,
    free_bytes: store::free_bytes,
};

pub(crate) struct State {
    /// One fill or refresh at a time.
    pub gate: tokio::sync::Mutex<()>,
    /// Repositories that are not cached, and until when they are not tried
    /// again.
    pub negative: Mutex<std::collections::HashMap<(PathBuf, String), fill::Refused>>,
    /// Repositories [`RepoCache::learn`] is filling or refreshing, or has
    /// waiting for the gate.
    pub learning: Mutex<std::collections::HashSet<(PathBuf, String)>>,
    /// Roots whose leftovers were swept.
    pub swept: Mutex<std::collections::HashSet<PathBuf>>,
}

pub(crate) fn state() -> &'static State {
    static S: OnceLock<State> = OnceLock::new();
    S.get_or_init(|| State {
        gate: tokio::sync::Mutex::new(()),
        negative: Mutex::new(Default::default()),
        learning: Mutex::new(Default::default()),
        swept: Mutex::new(Default::default()),
    })
}

/// Repositories [`RepoCache::learn`] has in hand at most: they take turns, so
/// more would only wait. One left out is learned the next time it is cloned.
const MAX_LEARNING: usize = 64;

/// One repository [`RepoCache::learn`] has in hand, until this is dropped.
struct Learning((PathBuf, String));

impl Learning {
    /// `None` when it is in hand already, or too many are.
    fn start(root: &Path, key: &str) -> Option<Self> {
        let id = (root.to_path_buf(), key.to_string());
        let mut all = state().learning.lock().unwrap_or_else(|e| e.into_inner());
        let of_this_cache = all.iter().filter(|(r, _)| r == root).count();
        // Built only when it is taken: dropping one takes this lock.
        (of_this_cache < MAX_LEARNING && all.insert(id.clone())).then(|| Self(id))
    }
}

impl Drop for Learning {
    fn drop(&mut self) {
        let mut all = state().learning.lock().unwrap_or_else(|e| e.into_inner());
        all.remove(&self.0);
    }
}

impl RepoCache {
    /// The cache in `root`.
    pub fn new(root: impl Into<PathBuf>, cfg: Config) -> Self {
        Self {
            root: root.into(),
            legacy: None,
            cfg,
            policy: STRICT,
        }
    }

    /// Unit tests mirror local repositories.
    #[cfg(all(test, unix))]
    pub(crate) fn allowing_local_repos(mut self) -> Self {
        self.policy = Policy {
            allow: "file,https",
            check_host: false,
            ..STRICT
        };
        self
    }

    /// The cache's directory in the cua home `home`: its own, never inside a
    /// directory a job may write to.
    pub fn root_in(home: &Path) -> PathBuf {
        home.join(DIR_NAME)
    }

    /// [`RepoCache::root_in`] of this machine's cua home.
    pub fn default_root() -> PathBuf {
        Self::root_in(&cua_home::cua_home())
    }

    /// The cache of the cua home `home`.
    pub fn in_home(home: &Path, cfg: Config) -> Self {
        Self {
            legacy: Some(home.join("job-cache").join("repos")),
            ..Self::new(Self::root_in(home), cfg)
        }
    }

    /// The cache of this machine's cua home.
    pub fn at_default(cfg: Config) -> Self {
        Self::in_home(&cua_home::cua_home(), cfg)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn config(&self) -> Config {
        self.cfg
    }

    /// The size cap in force: [`Config::cap_bytes`], else the smaller of
    /// [`DEFAULT_CAP_BYTES`] and a tenth of the disk that is free plus what
    /// the cache itself holds (so using the cache does not shrink it).
    pub fn cap_bytes(&self) -> u64 {
        if let Some(c) = self.cfg.cap_bytes {
            return c;
        }
        let held: u64 = store::entries(&self.root).iter().map(|e| e.bytes).sum();
        let free = store::free_bytes(if self.root.exists() {
            &self.root
        } else {
            self.root.parent().unwrap_or(&self.root)
        })
        .unwrap_or(DEFAULT_CAP_BYTES.saturating_mul(10));
        DEFAULT_CAP_BYTES.min(free.saturating_add(held) / 10)
    }

    /// Creates what a Space reads (the helper, the git config) and removes
    /// what an interrupted run left. Call before mounting, with the settings
    /// as they are now.
    pub fn prepare(&self) -> std::io::Result<()> {
        self.make_ready()?;
        if self.cfg.enabled && store::is_off(&self.root) {
            self.sync_config();
        }
        Ok(())
    }

    /// [`RepoCache::prepare`] for work that may have read its settings long
    /// ago: a cache turned off since stays off.
    fn make_ready(&self) -> std::io::Result<()> {
        store::make_dirs(&self.root)?;
        let swept = self.sweep_once()?;
        shim::write_helper(&self.root)?;
        if !self.root.join("gitconfig").exists() || swept {
            shim::write_config(&self.root)?;
        }
        Ok(())
    }

    /// Removes what an interrupted run left, once in this process. While
    /// another process changes the mirrors nothing is removed (its work in
    /// progress looks the same), and the next call tries again.
    fn sweep_once(&self) -> std::io::Result<bool> {
        if state().swept.lock().is_ok_and(|s| s.contains(&self.root)) {
            return Ok(false);
        }
        let Some(_lock) = store::try_lock(&self.root)? else {
            return Ok(false);
        };
        let first = state()
            .swept
            .lock()
            .is_ok_and(|mut s| s.insert(self.root.clone()));
        if first {
            self.retire_legacy();
            store::sweep_leftovers(&self.root);
        }
        Ok(first)
    }

    /// Empties the directory an older version kept the cache in.
    fn retire_legacy(&self) {
        if let Some(dir) = &self.legacy
            && let Err(e) = store::retire_legacy(dir)
        {
            tracing::debug!(error = %e, "repo cache: the old directory was not emptied");
        }
    }

    /// The directory to mount read-only at [`GUEST_ROOT`] in a container
    /// Space: `Some` while the cache is on and ready.
    pub fn mount_source(&self) -> Option<PathBuf> {
        (self.cfg.enabled && self.prepare().is_ok()).then(|| self.root.clone())
    }

    /// Makes the git config Spaces include match the setting: with the cache
    /// off it names no repository (running Spaces stop using their mirrors),
    /// on it names every verified one. Cheap; run after the setting changed.
    pub fn sync_config(&self) {
        if !self.root.exists() {
            return;
        }
        // First the mark: a fill that ends now writes the config too.
        if let Err(e) = store::set_off(&self.root, !self.cfg.enabled) {
            tracing::debug!(error = %e, "repo cache: the switch was not recorded");
        }
        let _ = if self.cfg.enabled {
            shim::write_config(&self.root)
        } else {
            store::write_atomic(
                &self.root.join("gitconfig"),
                shim::config_text(&[]).as_bytes(),
            )
        };
    }

    /// What Settings shows.
    pub fn status(&self) -> Status {
        let entries = store::entries(&self.root);
        let w = stats::week(&self.root);
        Status {
            enabled: self.cfg.enabled,
            repos: entries.len() as u32,
            bytes: entries.iter().map(|e| e.bytes).sum(),
            cap_bytes: self.cap_bytes(),
            hits: w.hits,
            misses: w.misses,
            seconds_saved: w.seconds_saved,
            bytes_saved: w.bytes_saved,
        }
    }

    /// Removes every mirror (the counters stay).
    pub fn clear(&self) {
        store::clear(&self.root);
        let _ = shim::write_config(&self.root);
    }

    /// The mirrors, least recently used first.
    pub fn entries(&self) -> Vec<Entry> {
        store::entries(&self.root)
    }

    /// What a command line clones: counts a repeat of a mirrored repository
    /// as used, a repository with no mirror as a miss, and in a running
    /// tokio runtime starts filling or refreshing each in the background.
    /// Never waits, never fails; nothing happens while the cache is off.
    pub fn learn(&self, text: &str) {
        if !self.cfg.enabled {
            return;
        }
        let repos = url::urls_in(text);
        if repos.is_empty() {
            return;
        }
        if store::is_off(&self.root) {
            self.sync_config();
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        for r in repos {
            if store::entry(&self.root, &r.key).is_some() {
                store::touch(&self.root, &r.key);
            } else {
                self.note_miss();
            }
            let Some(learning) = Learning::start(&self.root, &r.key) else {
                continue;
            };
            let me = self.clone();
            rt.spawn(async move {
                let _learning = learning;
                let _ = me.ensure(&r).await;
            });
        }
    }

    /// A clone that went the normal way.
    pub fn note_miss(&self) {
        stats::miss(&self.root);
        cua_telemetry::global().repo_cache("miss", "network", 0, 0, "none");
    }

    /// Takes what a Space's helper logged (see
    /// [`shim::take_log_command`]): counts the hits, with what each saved,
    /// and the mirrors it could not use. A mirror's use is written down once
    /// for the whole log: that waits for the disk, and a Space can log a
    /// thousand uses at once.
    pub fn ingest_guest_log(&self, text: &str) {
        let mut touched = std::collections::HashSet::new();
        for l in shim::parse_log(text) {
            match l.kind {
                shim::LogKind::HitLease | shim::LogKind::HitChecked => {
                    let Some(e) = store::entry(&self.root, &l.key) else {
                        continue;
                    };
                    if touched.insert(l.key.clone()) {
                        store::touch(&self.root, &l.key);
                    }
                    let saved = (e.fill_secs - f64::from(l.secs)).max(0.0);
                    stats::hit(&self.root, saved, e.bytes);
                    cua_telemetry::global().repo_cache(
                        "hit",
                        "local",
                        e.bytes,
                        saved.round() as u64,
                        "none",
                    );
                }
                shim::LogKind::Skipped | shim::LogKind::Failed | shim::LogKind::Kept => {
                    stats::fallback(&self.root);
                    let reason = match l.kind {
                        shim::LogKind::Skipped => "verify_failed",
                        shim::LogKind::Kept => "disk_full",
                        _ => "other",
                    };
                    cua_telemetry::global().repo_cache("fallback", "network", 0, 0, reason);
                    // A mirror whose packs changed under us is not served
                    // again.
                    if l.kind == shim::LogKind::Skipped {
                        self.drop_if_damaged(&l.key);
                    }
                }
            }
        }
    }

    /// Checks one mirror again and removes it when it does not pass. Not while
    /// mirrors are being changed: one whose packs a refresh just replaced is
    /// not damaged, and the refresh verifies it.
    fn drop_if_damaged(&self, key: &str) {
        let Ok(Some(_lock)) = store::try_lock(&self.root) else {
            return;
        };
        let Some(e) = store::entry(&self.root, key) else {
            return;
        };
        let dir = store::mirror_dir(&self.root, key);
        let intact = e.packs.iter().all(|p| {
            std::fs::metadata(dir.join("objects/pack").join(&p.name))
                .is_ok_and(|m| m.len() == p.size)
        });
        if !intact {
            store::drop_entry(&self.root, key);
            // Spaces report what they logged with the cache off, too.
            self.sync_config();
        }
    }

    /// Fills or refreshes the mirror of `repo` (see [`Outcome`]); one at a
    /// time. Never touches anything outside the cache directory.
    pub async fn ensure(&self, repo: &RepoUrl) -> Outcome {
        fill::ensure(self, repo).await
    }

    /// Keeps the cache within its cap, drops mirrors that no longer verify,
    /// and refreshes the ones used in the last week that were not refreshed
    /// for `older_than`, one at a time.
    pub async fn maintain(&self, older_than: Duration) {
        self.retire_legacy();
        if !self.cfg.enabled {
            self.sync_config();
            return;
        }
        let _ = self.prepare();
        fill::enforce_cap(self);
        let now = store::now_ms();
        for e in store::entries(&self.root).into_iter().rev() {
            let used_recently = now.saturating_sub(e.used_ms) < 7 * 24 * 3600 * 1000;
            let stale = now.saturating_sub(e.refreshed_ms) > older_than.as_millis() as u64;
            if used_recently
                && stale
                && let Ok(repo) = url::parse(&e.url)
            {
                let _ = self.ensure(&repo).await;
            }
        }
    }
}

/// A shared handle for the daemon.
pub type Shared = Arc<RepoCache>;
