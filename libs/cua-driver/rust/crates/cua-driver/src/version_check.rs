// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Is a newer release out? Answers `check-update`, the `check_for_update` MCP
//! tool and the banner that `mcp`, `serve` and `doctor` print to stderr.
//!
//! All three share one lookup ([`crate::release_source`]) and one on-disk
//! cache, so they never disagree on which version is the latest. The cache
//! answers for an hour, unless another build wrote it or it is behind the
//! running version.
//!
//! The banner runs in the background, never holds up its caller, and is
//! silent on every failure; a failed lookup is not retried for a few minutes.
//! `CUA_DRIVER_RS_UPDATE_CHECK=false`, `update_check_enabled = false` in
//! `config.json` and a source build each turn it off. Commands whose output
//! scripts parse must not call it.

use std::path::PathBuf;

use crate::clock::{iso8601, unix_now};
use crate::release_channel::{self, ReleaseChannel};
use crate::release_source::{self, FetchError};
use crate::telemetry::{capture_update_checked, UpdateCheckOutcome};
use crate::updater::{update_owner, UpdateOwner};

const CURRENT: &str = env!("CARGO_PKG_VERSION");

/// The cache file in the product's home (`~/.cua-driver/`).
const CACHE_FILE_NAME: &str = "version_check.json";

/// The home before the rename. [`migrate_legacy_cache`] empties it; nothing
/// here writes to it.
const LEGACY_HOME_SUBDIRECTORY: &str = ".cua-driver-rs";

/// Turns the banner off for one invocation.
const ENV_UPDATE_CHECK: &str = "CUA_DRIVER_RS_UPDATE_CHECK";

/// How long a cached answer is used without looking again.
const CACHE_REFRESH_SECONDS: u64 = 60 * 60;

/// How long the banner waits after a failed lookup. Explicit checks do not.
const ERROR_BACKOFF_SECONDS: u64 = 5 * 60;

/// Whether `now` is less than `seconds` after `since`. A time in the future
/// (a clock that moved back) is not recent.
fn is_recent(since: Option<u64>, now: u64, seconds: u64) -> bool {
    since.is_some_and(|since| since <= now && now - since < seconds)
}

// ── Banner ───────────────────────────────────────────────────────────────

/// Print a banner to stderr if a newer release is out, in the background.
/// Returns at once.
pub fn maybe_announce_update() {
    if !is_enabled() {
        tracing::debug!(target: "cua_driver::version_check",
                        "update check skipped (opt-out / pre-release build)");
        return;
    }
    let task = || {
        let Some((banner, looked_up)) =
            update_banner(CURRENT, update_owner().as_ref(), release_source::latest)
        else {
            return;
        };
        // Entry points can restart often, so count only the bounded lookups,
        // not every cached banner.
        if looked_up {
            capture_update_checked(UpdateCheckOutcome::Available);
        }
        if let Err(error) = std::io::Write::write_all(&mut std::io::stderr(), banner.as_bytes()) {
            tracing::debug!(target: "cua_driver::version_check", "failed to print banner: {error}");
        }
    };
    if tokio::runtime::Handle::try_current().is_ok() {
        tokio::task::spawn_blocking(task);
    } else {
        std::thread::Builder::new()
            .name("cua-version-check".into())
            .spawn(task)
            .ok();
    }
}

/// The banner to print, if any, and whether it took a lookup.
fn update_banner(
    current: &str,
    owner: Option<&UpdateOwner>,
    fetch: impl FnOnce(ReleaseChannel) -> Result<String, FetchError>,
) -> Option<(String, bool)> {
    if owner.is_some() {
        return None;
    }
    let channel = release_channel::selected().ok()?;
    let now = unix_now();
    let cached = read_cache();
    let use_cache = cached.is_usable(now, current, channel)
        || is_recent(cached.last_error_unix, now, ERROR_BACKOFF_SECONDS);
    let answer = look_up(&cached, use_cache, now, current, channel, fetch);
    let latest = answer.latest?;
    if !update_is_available(&latest, current, channel) {
        return None;
    }
    // Read again: another process may have saved a dismissal meanwhile.
    if read_cache().dismissed_versions.contains(&latest) {
        tracing::debug!(target: "cua_driver::version_check",
                        "newer version {latest} dismissed; skipping banner");
        return None;
    }
    let banner = format!(
        "\n\u{2728} cua-driver v{latest} is available (you have v{current}).\n   \
         Update with: cua-driver update\n   \
         Release notes: {}\n\n",
        release_notes_url(channel, &latest)
    );
    Some((banner, !answer.cache_hit))
}

/// Whether the banner may run: not opted out, and a published build. A source
/// build has no matching release to recommend.
fn is_enabled() -> bool {
    crate::env_vars::flag(ENV_UPDATE_CHECK) != Some(false)
        && config_flag() != Some(false)
        && ReleaseChannel::from_version(CURRENT).is_some()
}

/// `update_check_enabled` from the file `cua-driver config set` writes.
fn config_flag() -> Option<bool> {
    let config = std::fs::read(crate::bundle::app_paths().config_file?).ok()?;
    let config: serde_json::Value = serde_json::from_slice(&config).ok()?;
    config["update_check_enabled"].as_bool()
}

// ── Explicit checks ──────────────────────────────────────────────────────

/// The answer behind `check-update --json` and the `check_for_update` MCP
/// tool. Its fields are documented in the user-facing updating guide.
#[derive(serde::Serialize, Debug, Clone)]
pub struct UpdateState {
    pub current_version: String,
    pub current_channel: Option<&'static str>,
    pub selected_channel: Option<&'static str>,
    /// `None` when there is no answer; `error` says why.
    pub latest_version: Option<String>,
    pub update_available: bool,
    /// Always `"github_releases"`, on the wire so another source can be added
    /// without breaking consumers.
    pub source: &'static str,
    /// When this check ran, not when a cached answer was looked up.
    pub checked_at: String,
    pub cache_hit: bool,
    /// Both `None` unless an update is available.
    pub install_command: Option<String>,
    pub release_notes_url: Option<String>,
    /// Why a check is unavailable or failed. `latest_version` may still carry
    /// the last cached answer.
    pub error: Option<String>,
}

impl UpdateState {
    /// No answer, because of `error`.
    fn unanswered(error: Option<String>) -> Self {
        Self {
            current_version: CURRENT.to_owned(),
            current_channel: ReleaseChannel::from_version(CURRENT).map(ReleaseChannel::as_str),
            selected_channel: None,
            latest_version: None,
            update_available: false,
            source: "github_releases",
            checked_at: iso8601(unix_now()),
            cache_hit: false,
            install_command: None,
            release_notes_url: None,
            error,
        }
    }

    /// The state of an install that something else updates.
    pub(crate) fn managed_by(owner: &UpdateOwner) -> Self {
        Self::unanswered(Some(owner.guidance()))
    }
}

/// Count an explicit check. Only the outcome is counted.
pub(crate) fn capture_update_state(state: &UpdateState) {
    capture_update_checked(if state.update_available {
        UpdateCheckOutcome::Available
    } else if state.latest_version.is_some() {
        UpdateCheckOutcome::UpToDate
    } else {
        UpdateCheckOutcome::Unavailable
    });
}

/// Check for a newer release. `no_cache` looks again even when the cache is
/// young. A failure is reported in the state, never as a panic.
pub fn check_update_state(no_cache: bool) -> UpdateState {
    match update_owner() {
        Some(owner) => UpdateState::managed_by(&owner),
        None => check_with(no_cache, release_source::latest),
    }
}

fn check_with(
    no_cache: bool,
    fetch: impl FnOnce(ReleaseChannel) -> Result<String, FetchError>,
) -> UpdateState {
    let channel = match release_channel::selected() {
        Ok(channel) => channel,
        Err(error) => {
            return UpdateState::unanswered(Some(format!(
                "{error}; run `cua-driver channel set stable` or `cua-driver channel set nightly` to repair it"
            )));
        }
    };
    let now = unix_now();
    let cached = read_cache();
    let use_cache = !no_cache && cached.is_usable(now, CURRENT, channel);
    let answer = look_up(&cached, use_cache, now, CURRENT, channel, fetch);
    let update = answer
        .latest
        .as_deref()
        .filter(|latest| update_is_available(latest, CURRENT, channel));
    UpdateState {
        selected_channel: Some(channel.as_str()),
        update_available: update.is_some(),
        install_command: update.map(|_| crate::updater::manual_install_one_liner()),
        release_notes_url: update.map(|latest| release_notes_url(channel, latest)),
        latest_version: answer.latest,
        checked_at: iso8601(now),
        cache_hit: answer.cache_hit,
        ..UpdateState::unanswered(answer.error)
    }
}

fn release_notes_url(channel: ReleaseChannel, version: &str) -> String {
    format!(
        "https://github.com/trycua/cua/releases/tag/{}{version}",
        channel.tag_prefix()
    )
}

/// Whether `latest` is strictly newer than `current`. A malformed version is
/// never newer: missing an update beats announcing one that does not exist.
pub fn is_newer(latest: &str, current: &str) -> bool {
    let parse = semver::Version::parse;
    matches!((parse(latest), parse(current)), (Ok(latest), Ok(current)) if latest > current)
}

/// Whether `latest`, from the `selected` channel, should replace `current`.
/// After a channel switch any version of the new channel should.
pub fn update_is_available(latest: &str, current: &str, selected: ReleaseChannel) -> bool {
    ReleaseChannel::from_version(current).is_some_and(|channel| channel != selected)
        || is_newer(latest, current)
}

// ── Lookup and cache ─────────────────────────────────────────────────────

struct Answer {
    latest: Option<String>,
    cache_hit: bool,
    error: Option<String>,
}

/// The latest version from the cache, or from `fetch`. A failed lookup falls
/// back to a cached answer that is still trusted, and keeps its error.
fn look_up(
    cached: &VersionCache,
    use_cache: bool,
    now: u64,
    current: &str,
    channel: ReleaseChannel,
    fetch: impl FnOnce(ReleaseChannel) -> Result<String, FetchError>,
) -> Answer {
    let error = if use_cache {
        None
    } else {
        match fetch(channel) {
            Ok(latest) => {
                cached.save_result(now, current, channel, &latest);
                return Answer {
                    latest: Some(latest),
                    cache_hit: false,
                    error: None,
                };
            }
            Err(error) => {
                tracing::debug!(target: "cua_driver::version_check", "fetch failed: {error}");
                save_cache(&VersionCache {
                    last_error_unix: Some(now),
                    ..cached.clone()
                });
                Some(error.to_string())
            }
        }
    };
    let latest = cached.trusted_latest(current, channel).map(str::to_owned);
    Answer {
        cache_hit: latest.is_some(),
        latest,
        error,
    }
}

/// The shape of `version_check.json`.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct VersionCache {
    #[serde(skip_serializing_if = "Option::is_none")]
    last_checked_unix: Option<u64>,
    /// `last_checked_unix` for people reading the file.
    #[serde(skip_serializing_if = "Option::is_none")]
    last_checked_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    channel: Option<String>,
    /// The build that wrote `latest_version`.
    #[serde(skip_serializing_if = "Option::is_none")]
    checked_by_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_error_unix: Option<u64>,
    dismissed_versions: Vec<String>,
}

impl VersionCache {
    /// The cached version, unless it cannot be right: it is for another
    /// channel, it is behind the running version, or another build wrote it.
    /// An install since then is exactly when "latest" has moved.
    fn trusted_latest(&self, current: &str, channel: ReleaseChannel) -> Option<&str> {
        let latest = self.latest_version.as_deref()?;
        let behind_installed =
            ReleaseChannel::from_version(current) == Some(channel) && is_newer(current, latest);
        (self.channel.as_deref().unwrap_or("stable") == channel.as_str()
            && self.checked_by_version.as_deref() == Some(current)
            && !behind_installed)
            .then_some(latest)
    }

    /// Whether the cached version is trusted and young enough to skip a lookup.
    fn is_usable(&self, now: u64, current: &str, channel: ReleaseChannel) -> bool {
        is_recent(self.last_checked_unix, now, CACHE_REFRESH_SECONDS)
            && self.trusted_latest(current, channel).is_some()
    }

    /// Save a lookup's answer, keeping the user's dismissals.
    fn save_result(&self, now: u64, current: &str, channel: ReleaseChannel, latest: &str) {
        save_cache(&Self {
            last_checked_unix: Some(now),
            last_checked_at: Some(iso8601(now)),
            latest_version: Some(latest.to_owned()),
            channel: Some(channel.as_str().to_owned()),
            checked_by_version: Some(current.to_owned()),
            last_error_unix: None,
            dismissed_versions: self.dismissed_versions.clone(),
        });
    }
}

/// Save what `cua-driver update` just looked up and told the user.
pub(crate) fn record_latest(channel: ReleaseChannel, latest: &str) {
    read_cache().save_result(unix_now(), CURRENT, channel, latest);
}

/// Forget the cached answer, keeping dismissals: what was the latest before an
/// install says nothing about now.
pub(crate) fn invalidate_cache() {
    save_cache(&VersionCache {
        dismissed_versions: read_cache().dismissed_versions,
        ..Default::default()
    });
}

fn cache_path() -> Option<PathBuf> {
    Some(crate::bundle::app_paths().home?.join(CACHE_FILE_NAME))
}

/// The saved cache, or an empty one when it is missing or unreadable.
fn read_cache() -> VersionCache {
    migrate_legacy_cache();
    cache_path()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|cache| serde_json::from_slice(&cache).ok())
        .unwrap_or_default()
}

fn save_cache(cache: &VersionCache) {
    if let Err(error) = write_cache(cache) {
        tracing::debug!(target: "cua_driver::version_check", "failed to write cache: {error}");
    }
}

fn write_cache(cache: &VersionCache) -> std::io::Result<()> {
    let path = cache_path().ok_or(std::io::ErrorKind::NotFound)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, serde_json::to_string_pretty(cache)?)
}

/// `None` for the source-build product, which never used the old home.
fn legacy_cache_path() -> Option<PathBuf> {
    if crate::bundle::is_local_installation() {
        return None;
    }
    let home = crate::bundle::app_paths().user_home?;
    Some(home.join(LEGACY_HOME_SUBDIRECTORY).join(CACHE_FILE_NAME))
}

/// Move a cache from the old home, so the user's dismissals survive, and
/// remove that directory once it is empty. Best effort; a cache already in the
/// current home wins.
fn migrate_legacy_cache() {
    let (Some(legacy), Some(current)) = (legacy_cache_path(), cache_path()) else {
        return;
    };
    if !legacy.is_file() {
        return;
    }
    if !current.is_file() {
        let moved = current
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::rename(&legacy, &current));
        if moved.is_err() {
            return;
        }
    }
    let _ = std::fs::remove_file(&legacy);
    if let Some(parent) = legacy.parent() {
        let _ = std::fs::remove_dir(parent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env_vars::Overrides;
    use ReleaseChannel::{Nightly, Stable};

    /// Run `test` with a home of its own, never the developer's.
    fn with_isolated_home<R>(test: impl FnOnce(&std::path::Path) -> R) -> R {
        let home = tempfile::tempdir().unwrap();
        let mut env = Overrides::new();
        env.set("HOME", home.path())
            .set("USERPROFILE", home.path())
            .unset("CUA_DRIVER_RS_HOME");
        test(home.path())
    }

    /// A stable answer that `built_by` looked up `age` seconds before `now`.
    fn seeded(now: u64, age: u64, latest: &str, built_by: Option<&str>) -> VersionCache {
        VersionCache {
            last_checked_unix: Some(now - age),
            last_checked_at: Some(iso8601(now - age)),
            latest_version: Some(latest.into()),
            channel: Some("stable".into()),
            checked_by_version: built_by.map(Into::into),
            ..Default::default()
        }
    }

    /// The banner for `current` when a lookup would answer `fetched`, and
    /// whether it looked.
    fn banner(current: &str, fetched: Result<&str, &str>) -> (Option<String>, bool) {
        let mut looked = false;
        let banner = update_banner(current, None, |_| {
            looked = true;
            fetched
                .map(str::to_owned)
                .map_err(|error| FetchError::Other(error.to_owned()))
        });
        if let Some((_, fresh)) = &banner {
            assert_eq!(*fresh, looked && fetched.is_ok());
        }
        (banner.map(|(text, _)| text), looked)
    }

    #[test]
    fn a_managed_install_is_never_checked() {
        for owner in [
            UpdateOwner::Pacman,
            UpdateOwner::HostApp("Cua Spaces".to_owned()),
            UpdateOwner::PythonPackage,
        ] {
            let banner = update_banner("0.24.0", Some(&owner), |_| {
                panic!("managed startup must not fetch")
            });
            assert!(banner.is_none());

            let state = UpdateState::managed_by(&owner);
            assert!(!state.update_available && !state.cache_hit);
            assert_eq!(state.selected_channel, None);
            assert_eq!(state.latest_version, None);
            assert_eq!(state.install_command, None);
            assert_eq!(state.release_notes_url, None);
            assert_eq!(state.error, Some(owner.guidance()));
        }
    }

    #[test]
    fn a_broken_channel_file_is_reported_and_nothing_is_fetched() {
        with_isolated_home(|home| {
            let home = home.join(format!(".{}", crate::bundle::state_namespace()));
            std::fs::create_dir_all(&home).unwrap();
            std::fs::write(home.join("release-channel"), "invalid-channel\n").unwrap();
            let state = check_with(true, |_| panic!("must not fetch"));
            assert!(state
                .error
                .unwrap()
                .contains("run `cua-driver channel set stable`"));
            assert_eq!(state.selected_channel, None);
            assert!(update_banner("0.1.3", None, |_| panic!("must not fetch")).is_none());
        });
    }

    #[test]
    fn versions_compare_as_semver_and_malformed_ones_are_never_newer() {
        assert!(is_newer("0.2.0", "0.1.99"));
        assert!(!is_newer("0.2.0", "0.2.0"));
        assert!(!is_newer("not-a-version", "0.1.3"));
        assert!(!is_newer("0.1.4", "broken"));
    }

    #[test]
    fn channel_mismatch_is_available_even_when_target_version_is_lower() {
        let nightly = "0.19.4-nightly.20260812.42";
        assert!(update_is_available("0.19.3", nightly, Stable));
        assert!(!update_is_available("0.19.3", "0.19.4", Stable));
        assert!(!update_is_available("0.19.3", "0.19.4-dev", Stable));
    }

    #[test]
    fn cache_lands_in_the_canonical_home() {
        with_isolated_home(|home| {
            save_cache(&VersionCache::default());
            assert!(home
                .join(format!(".{}", crate::bundle::state_namespace()))
                .join(CACHE_FILE_NAME)
                .is_file());
            // The pre-rename home must not be re-created behind the
            // installer's back — sweeping it is what the installer does.
            assert!(!home.join(LEGACY_HOME_SUBDIRECTORY).exists());
        });
    }

    #[test]
    fn legacy_cache_is_migrated_and_its_home_removed() {
        with_isolated_home(|home| {
            let legacy_home = home.join(LEGACY_HOME_SUBDIRECTORY);
            std::fs::create_dir_all(&legacy_home).unwrap();
            std::fs::write(
                legacy_home.join(CACHE_FILE_NAME),
                r#"{"latest_version":"0.1.4","dismissed_versions":["0.1.4"]}"#,
            )
            .unwrap();

            let migrated = read_cache();
            assert_eq!(migrated.latest_version.as_deref(), Some("0.1.4"));
            assert_eq!(migrated.dismissed_versions, vec!["0.1.4".to_owned()]);
            assert!(home
                .join(format!(".{}", crate::bundle::state_namespace()))
                .join(CACHE_FILE_NAME)
                .is_file());
            assert!(!legacy_home.exists());
        });
    }

    #[test]
    fn migration_leaves_a_legacy_home_that_still_holds_other_files() {
        with_isolated_home(|home| {
            let legacy_home = home.join(LEGACY_HOME_SUBDIRECTORY);
            std::fs::create_dir_all(&legacy_home).unwrap();
            std::fs::write(legacy_home.join(CACHE_FILE_NAME), "{}").unwrap();
            std::fs::write(legacy_home.join(".telemetry_id"), "not-ours").unwrap();

            let _ = read_cache();

            // Our file is gone, somebody else's is untouched: the empty-dir
            // removal must never turn into a recursive delete.
            assert!(!legacy_home.join(CACHE_FILE_NAME).exists());
            assert!(legacy_home.join(".telemetry_id").is_file());
        });
    }

    #[test]
    fn failed_migration_preserves_the_legacy_cache() {
        with_isolated_home(|home| {
            let legacy_home = home.join(LEGACY_HOME_SUBDIRECTORY);
            let legacy_cache = legacy_home.join(CACHE_FILE_NAME);
            let legacy_json = r#"{"latest_version":"0.1.4","dismissed_versions":["0.1.4"]}"#;
            std::fs::create_dir_all(&legacy_home).unwrap();
            std::fs::write(&legacy_cache, legacy_json).unwrap();

            // A regular file at the canonical home prevents parent-directory
            // creation, making migration fail deterministically on every platform.
            std::fs::write(
                home.join(format!(".{}", crate::bundle::state_namespace())),
                "not a directory",
            )
            .unwrap();

            assert!(read_cache().latest_version.is_none());
            assert!(legacy_cache.is_file());
            let preserved = std::fs::read_to_string(legacy_cache).unwrap();
            assert_eq!(preserved, legacy_json);
        });
    }

    #[test]
    fn a_young_answer_is_announced_without_a_lookup_and_an_old_one_is_replaced() {
        with_isolated_home(|_| {
            save_cache(&seeded(unix_now(), 30 * 60, "0.1.4", Some("0.1.3")));
            let (text, looked) = banner("0.1.3", Ok("0.1.5"));
            assert!(!looked);
            assert_eq!(
                text.unwrap(),
                "\n\u{2728} cua-driver v0.1.4 is available (you have v0.1.3).\n   \
                 Update with: cua-driver update\n   \
                 Release notes: https://github.com/trycua/cua/releases/tag/cua-driver-rs-v0.1.4\n\n"
            );

            save_cache(&seeded(unix_now(), 2 * 60 * 60, "0.1.3", Some("0.1.3")));
            let (text, looked) = banner("0.1.3", Ok("0.1.4"));
            assert!(looked);
            assert!(text.unwrap().contains("v0.1.4 is available"));
        });
    }

    #[test]
    fn dismissed_latest_suppresses_banner() {
        with_isolated_home(|_| {
            save_cache(&VersionCache {
                dismissed_versions: vec!["0.1.4".into()],
                ..seeded(unix_now(), 0, "0.1.4", Some("0.1.3"))
            });
            assert_eq!(banner("0.1.3", Ok("0.1.4")), (None, false));
        });
    }

    #[test]
    fn result_cache_is_usable_only_when_young_and_from_this_build() {
        let now = 1_800_000_000;
        let usable = |age, latest, built_by, current, channel| {
            seeded(now, age, latest, built_by).is_usable(now, current, channel)
        };
        let old_build = Some("0.33.0");
        assert!(usable(60, "0.34.0", old_build, "0.33.0", Stable));
        assert!(!usable(60, "0.34.0", old_build, "0.33.0", Nightly));
        // Older than the hour.
        assert!(!usable(2 * 3600, "0.34.0", old_build, "0.33.0", Stable));
        // Written by another build, before an install replaced the binary.
        assert!(!usable(60, "0.33.4", old_build, "0.34.0", Stable));
        // An old cache with no build recorded.
        assert!(!usable(60, "0.33.4", None, "0.33.4", Stable));
        // Behind the running version.
        assert!(!usable(60, "0.33.4", Some("0.34.0"), "0.34.0", Stable));
        // From the future, after the clock moved back.
        let future = seeded(now + 3600, 0, "0.34.0", old_build);
        assert!(!future.is_usable(now, "0.33.0", Stable));
    }

    #[test]
    fn stale_cache_from_older_build_is_replaced_not_announced() {
        with_isolated_home(|_| {
            // A young cache saying 0.33.4, written by the 0.33.4 build, read by
            // the 0.34.0 build that replaced it.
            save_cache(&seeded(unix_now(), 600, "0.33.4", Some("0.33.4")));
            assert_eq!(banner("0.34.0", Ok("0.34.0")), (None, true));
            let refreshed = read_cache();
            assert_eq!(refreshed.latest_version.as_deref(), Some("0.34.0"));
            assert_eq!(refreshed.checked_by_version.as_deref(), Some("0.34.0"));
        });
    }

    #[test]
    fn failed_lookup_backs_off_but_never_serves_an_untrusted_result() {
        with_isolated_home(|_| {
            let failing = || banner("0.33.0", Err("rate limited"));
            let expired = |latest, built_by| {
                save_cache(&seeded(unix_now(), 2 * 3600, latest, Some(built_by)));
            };
            // Another build's answer is not a fallback.
            expired("0.99.0", "0.33.4");
            assert_eq!(failing(), (None, true));

            // This build's expired answer is, and the failure is recorded.
            expired("0.34.0", "0.33.0");
            let (text, looked) = failing();
            assert!(looked && text.unwrap().contains("v0.34.0 is available"));
            let after = read_cache();
            assert!(after.last_error_unix.is_some());
            assert_eq!(after.latest_version.as_deref(), Some("0.34.0"));

            // The lookup is not retried straight away.
            let (text, looked) = failing();
            assert!(!looked && text.unwrap().contains("v0.34.0 is available"));
        });
    }

    #[test]
    fn failed_lookup_reports_its_error_next_to_the_cached_version() {
        with_isolated_home(|_| {
            save_cache(&seeded(unix_now(), 60, CURRENT, Some(CURRENT)));

            // `--no-cache` skips the young cache, and the lookup fails.
            let state = check_with(true, |_| {
                Err(FetchError::Other("no matching release found".into()))
            });
            assert_eq!(state.latest_version.as_deref(), Some(CURRENT));
            assert!(state.cache_hit);
            assert_eq!(state.error.as_deref(), Some("no matching release found"));

            // A plain cache hit never looks upstream and is not an error.
            let state = check_with(false, |_| panic!("a usable cache must not fetch"));
            assert!(state.cache_hit);
            assert!(state.error.is_none());
        });
    }

    #[test]
    fn an_available_update_says_how_to_install_it() {
        with_isolated_home(|_| {
            let state = check_with(true, |_| Ok("999.0.0".into()));
            assert!(state.update_available && !state.cache_hit);
            assert_eq!(
                state.install_command,
                Some(crate::updater::manual_install_one_liner())
            );
            assert_eq!(
                state.release_notes_url.as_deref(),
                Some("https://github.com/trycua/cua/releases/tag/cua-driver-rs-v999.0.0")
            );
            let state = check_with(true, |_| Ok(CURRENT.into()));
            assert!(!state.update_available);
            assert_eq!(
                (state.install_command, state.release_notes_url),
                (None, None)
            );
        });
    }

    #[test]
    fn invalidate_cache_drops_the_result_and_keeps_dismissals() {
        with_isolated_home(|_| {
            save_cache(&VersionCache {
                dismissed_versions: vec!["0.33.4".into()],
                ..seeded(unix_now(), 60, "0.33.4", Some("0.33.4"))
            });
            invalidate_cache();
            let after = read_cache();
            assert!(after.latest_version.is_none());
            assert!(after.last_checked_unix.is_none());
            assert!(after.checked_by_version.is_none());
            assert_eq!(after.dismissed_versions, ["0.33.4"]);
        });
    }

    #[test]
    fn the_environment_or_the_config_turns_the_banner_off() {
        with_isolated_home(|home| {
            let config = home.join(".cua-driver/config.json");
            std::fs::create_dir_all(config.parent().unwrap()).unwrap();
            let mut env = Overrides::new();
            env.unset(ENV_UPDATE_CHECK);
            assert!(is_enabled(), "a published build checks by default");
            std::fs::write(
                &config,
                r#"{"update_check_enabled": true, "other_key": 42}"#,
            )
            .unwrap();
            assert!(is_enabled());
            for off in ["false", "0", "off"] {
                env.set(ENV_UPDATE_CHECK, off);
                assert!(!is_enabled(), "{off}");
            }
            env.unset(ENV_UPDATE_CHECK);
            std::fs::write(&config, r#"{"update_check_enabled": false}"#).unwrap();
            assert!(!is_enabled());
        });
    }
}
