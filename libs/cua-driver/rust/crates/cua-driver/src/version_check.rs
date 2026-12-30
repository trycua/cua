// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! "Is there a newer release?" for `check-update` and `update`.
//!
//! The latest release comes from [`crate::release_source`] (the installer's own
//! version pin first, GitHub's REST API only as a fallback) and is cached on
//! disk for an hour. A cached answer is ignored when a different build wrote it
//! (the binary was replaced since) or when it is older than the running
//! version. Nothing here runs unless the user asks for it.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// Disk-resident cache file (sibling of the telemetry artifacts under
/// `~/.cua-driver/`). Holds the last-seen latest version plus the list
/// of versions the user has actively dismissed.
const CACHE_FILE_NAME: &str = "version_check.json";

/// The pre-rename home. [`migrate_legacy_cache`] moves a cache written
/// there by an older build into the canonical home and drops the directory
/// once it is empty — same shape as the telemetry and skill-pack
/// migrations. Nothing in this module writes here.
const LEGACY_HOME_SUBDIRECTORY: &str = ".cua-driver-rs";

/// Refresh threshold for a cached *result*. Short enough that a release
/// published today is visible within the hour.
const CACHE_REFRESH_SECONDS: u64 = 60 * 60; // 1 hour

/// Tag-name prefix used by the Rust-port releases on the trycua/cua repo.
/// Releases tagged with anything else (e.g. the Swift port's
/// `cua-driver-v*`) are filtered out so we never recommend the wrong binary.
pub const RELEASE_TAG_PREFIX: &str = "cua-driver-rs-v";
pub const NIGHTLY_RELEASE_TAG_PREFIX: &str = "nightly-cua-driver-rs-v";

// ── Public API ───────────────────────────────────────────────────────────

/// Structured snapshot returned by [`check_update_state`] — the canonical
/// payload behind `cua-driver check-update --json` and `cua-driver update
/// --json`. Hermes branches on `update_available`.
///
/// Fields mirror the JSON schema documented in the user-facing
/// `getting-started/updating` page; field names use snake_case so a
/// serde-default JSON serialise round-trips cleanly into typed consumers
/// without a Deserialize impl on their side.
#[derive(serde::Serialize, Debug, Clone)]
pub struct UpdateState {
    pub current_version: String,
    pub current_channel: Option<&'static str>,
    pub selected_channel: Option<&'static str>,
    /// `None` when upstream checking is unavailable or failed without a cache —
    /// the `error` field carries the human-readable reason.
    pub latest_version: Option<String>,
    pub update_available: bool,
    /// Always `"github_releases"` today. A constant on the wire so future
    /// alternate sources (private registries, mirrors) can be slotted in
    /// without breaking existing consumers that key off this string.
    pub source: &'static str,
    /// ISO-8601 UTC timestamp of when this check ran (NOT when the cached
    /// result was originally fetched — see `cache_hit`).
    pub checked_at: String,
    /// `true` when the result came from the on-disk cache.
    pub cache_hit: bool,
    /// Shell one-liner to apply the update. `None` when already up-to-date
    /// or the check failed.
    pub install_command: Option<String>,
    /// URL of the release notes page on GitHub. `None` when already
    /// up-to-date or the check failed.
    pub release_notes_url: Option<String>,
    /// Human-readable reason an upstream check is unavailable or failed.
    /// `latest_version` may still carry the last cached answer (`cache_hit`).
    pub error: Option<String>,
}

/// Run a check and return a structured result.
///
/// Respects the 1-hour `CACHE_REFRESH_SECONDS` unless `no_cache=true`, which forces a
/// fresh lookup (and rewrites the cache on success).
///
/// Never panics, never returns an error type — fetch failures land in
/// `UpdateState.error` with a non-empty `current_version` so consumers
/// always get a well-formed payload they can branch on.
pub fn check_update_state(no_cache: bool) -> UpdateState {
    check_update_state_with_owner(no_cache, crate::updater::update_owner())
}

pub(crate) fn check_update_state_with_owner(
    no_cache: bool,
    owner: Option<crate::updater::UpdateOwner>,
) -> UpdateState {
    check_update_state_with_fetch(no_cache, owner, fetch_latest_version_for)
}

/// [`check_update_state_with_owner`] with the release lookup injected, so
/// tests can drive it without the network.
fn check_update_state_with_fetch(
    no_cache: bool,
    owner: Option<crate::updater::UpdateOwner>,
    fetch: impl FnOnce(
        crate::release_channel::ReleaseChannel,
    ) -> Result<String, crate::release_source::FetchError>,
) -> UpdateState {
    let current = env!("CARGO_PKG_VERSION").to_owned();
    let now = unix_now();
    let checked_at = iso8601(now);

    let current_channel = crate::release_channel::ReleaseChannel::from_version(&current);
    if let Some(owner) = owner {
        return UpdateState {
            current_version: current,
            current_channel: current_channel.map(|channel| channel.as_str()),
            selected_channel: None,
            latest_version: None,
            update_available: false,
            source: "github_releases",
            checked_at,
            cache_hit: false,
            install_command: None,
            release_notes_url: None,
            error: Some(owner.guidance()),
        };
    }
    let selected_channel = match crate::release_channel::selected() {
        Ok(channel) => channel,
        Err(error) => {
            return UpdateState {
                current_version: current,
                current_channel: current_channel.map(|channel| channel.as_str()),
                selected_channel: None,
                latest_version: None,
                update_available: false,
                source: "github_releases",
                checked_at,
                cache_hit: false,
                install_command: None,
                release_notes_url: None,
                error: Some(format!(
                    "{error}; run `cua-driver channel set stable` or `cua-driver channel set nightly` to repair it"
                )),
            };
        }
    };

    let cached = read_cache().unwrap_or_default();

    // Honour the cache unless caller explicitly asked us to bypass it.
    // Mirrors `npm outdated --no-cache` / `brew update --force` semantics.
    let use_cache = !no_cache && cache_is_usable(&cached, now, &current, selected_channel);

    let (latest, cache_hit, fetch_error) = if use_cache {
        (cached.latest_version.clone(), true, None)
    } else {
        match fetch(selected_channel) {
            Ok(v) => {
                // Persist on success so the next launch can reuse the answer.
                persist_result(&cached, now, &current, selected_channel, &v);
                (Some(v), false, None)
            }
            Err(e) => {
                tracing::debug!(target: "cua_driver::version_check",
                                "fetch failed: {e}");
                // Fall back to a cached answer we still trust (same build and
                // channel, not behind the running version) — better a slightly
                // old answer than none, as long as the error is reported with it.
                let fallback = cached
                    .latest_version
                    .clone()
                    .filter(|_| cache_is_trustworthy(&cached, &current, selected_channel));
                let cache_hit = fallback.is_some();
                (fallback, cache_hit, Some(e.to_string()))
            }
        }
    };

    let update_available = latest
        .as_deref()
        .map(|latest| update_is_available(latest, &current, current_channel, selected_channel))
        .unwrap_or(false);

    let (install_command, release_notes_url) = if update_available {
        let l = latest.as_deref().unwrap_or("");
        (
            Some(crate::updater::manual_install_one_liner()),
            Some(format!(
                "https://github.com/trycua/cua/releases/tag/{}{l}",
                tag_prefix(selected_channel)
            )),
        )
    } else {
        (None, None)
    };

    UpdateState {
        current_version: current,
        current_channel: current_channel.map(|channel| channel.as_str()),
        selected_channel: Some(selected_channel.as_str()),
        latest_version: latest,
        update_available,
        source: "github_releases",
        checked_at,
        cache_hit,
        install_command,
        release_notes_url,
        error: fetch_error,
    }
}

// ── Cache policy ─────────────────────────────────────────────────────────

/// The cache may be consulted for this build and channel at all.
///
/// Rejects an answer that cannot be right: it names another channel, it was
/// written by a different build (the binary was replaced since, so "latest"
/// has likely moved), or it is older than the running version.
fn cache_is_trustworthy(
    cached: &VersionCache,
    current: &str,
    channel: crate::release_channel::ReleaseChannel,
) -> bool {
    let Some(latest) = cached.latest_version.as_deref() else {
        return false;
    };
    let channel_matches = cached.channel.as_deref().unwrap_or("stable") == channel.as_str();
    let same_build = cached.checked_by_version.as_deref() == Some(current);
    let behind_installed = crate::release_channel::ReleaseChannel::from_version(current)
        == Some(channel)
        && is_newer(current, latest);
    channel_matches && same_build && !behind_installed
}

/// The cache is trustworthy *and* young enough to skip the lookup.
fn cache_is_usable(
    cached: &VersionCache,
    now: u64,
    current: &str,
    channel: crate::release_channel::ReleaseChannel,
) -> bool {
    let fresh = cached
        .last_checked_unix
        .map(|t| t <= now && now - t < CACHE_REFRESH_SECONDS)
        .unwrap_or(false);
    fresh && cache_is_trustworthy(cached, current, channel)
}

/// Record a successful lookup, keeping the user's dismissals.
fn persist_result(
    previous: &VersionCache,
    now: u64,
    current: &str,
    channel: crate::release_channel::ReleaseChannel,
    latest: &str,
) {
    let cache = VersionCache {
        last_checked_unix: Some(now),
        last_checked_at: Some(iso8601(now)),
        latest_version: Some(latest.to_owned()),
        channel: Some(channel.as_str().to_owned()),
        checked_by_version: Some(current.to_owned()),
        dismissed_versions: previous.dismissed_versions.clone(),
    };
    if let Err(e) = write_cache(&cache) {
        tracing::debug!(target: "cua_driver::version_check", "failed to write cache: {e}");
    }
}

/// Drop the cached result (keeping dismissals) so the next check looks again.
///
/// Called after a successful install: the answer that was true before the
/// install says nothing about what is latest now.
pub(crate) fn invalidate_cache() {
    let Some(previous) = read_cache() else { return };
    let cache = VersionCache {
        dismissed_versions: previous.dismissed_versions,
        ..Default::default()
    };
    if let Err(e) = write_cache(&cache) {
        tracing::debug!(target: "cua_driver::version_check", "failed to invalidate cache: {e}");
    }
}

/// Record the result of an explicit `cua-driver update` lookup so the cache
/// reflects what the user was just told.
pub(crate) fn record_latest(channel: crate::release_channel::ReleaseChannel, latest: &str) {
    let previous = read_cache().unwrap_or_default();
    persist_result(
        &previous,
        unix_now(),
        env!("CARGO_PKG_VERSION"),
        channel,
        latest,
    );
}

// ── Semver comparison ────────────────────────────────────────────────────

/// True when `latest` is strictly newer than `current` under semver.
///
/// Unparseable inputs return `false` so a broken release tag or
/// `CARGO_PKG_VERSION` quirk can never produce a spurious "update
/// available" answer. We'd rather miss a real update than nag the user
/// about a phantom one.
pub fn is_newer(latest: &str, current: &str) -> bool {
    let Ok(l) = semver::Version::parse(latest) else {
        return false;
    };
    let Ok(c) = semver::Version::parse(current) else {
        return false;
    };
    l > c
}

pub fn update_is_available(
    latest: &str,
    current: &str,
    current_channel: Option<crate::release_channel::ReleaseChannel>,
    selected_channel: crate::release_channel::ReleaseChannel,
) -> bool {
    current_channel
        .map(|channel| channel != selected_channel)
        .unwrap_or(false)
        || is_newer(latest, current)
}

// ── On-disk cache ────────────────────────────────────────────────────────

/// Serialised shape of `~/.cua-driver/version_check.json`.
///
/// `last_checked_unix` is the source of truth for cache-age decisions;
/// `last_checked_at` is the same instant rendered as ISO-8601 for human
/// inspection of the file. Both fields are optional so we can write
/// partial state (e.g. only a dismissed list) without forcing a sentinel.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct VersionCache {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checked_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checked_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    /// Version of the cua-driver build that wrote `latest_version`. A cache
    /// written by another build is not trusted: the binary was replaced since
    /// (an install or update), which is exactly when "latest" has moved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_by_version: Option<String>,
    /// Versions the user dismissed in an older release, kept as they are.
    #[serde(default)]
    pub dismissed_versions: Vec<String>,
}

/// Read the cache file. Returns `None` when missing / unreadable / not
/// valid JSON — callers fall back to the default (empty) shape.
fn read_cache() -> Option<VersionCache> {
    migrate_legacy_cache();
    let path = cache_path()?;
    let raw = std::fs::read_to_string(&path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Write the cache file. Creates the parent directory if missing.
/// IO errors propagate so the caller can decide whether to log; the
/// fire-and-forget callers in this module always swallow them.
fn write_cache(cache: &VersionCache) -> std::io::Result<()> {
    let path = cache_path().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no HOME / USERPROFILE — cannot resolve version_check cache path",
        )
    })?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(cache)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    std::fs::write(&path, json)
}

fn home_root() -> Option<PathBuf> {
    crate::bundle::app_paths().user_home
}

fn cache_path() -> Option<PathBuf> {
    Some(crate::bundle::app_paths().home?.join(CACHE_FILE_NAME))
}

/// Pre-rename cache location. `None` for the source-build product, which
/// has always used its own `~/.cua-driver-local/` home and never wrote here.
fn legacy_cache_path() -> Option<PathBuf> {
    if crate::bundle::is_local_installation() {
        return None;
    }
    Some(
        home_root()?
            .join(LEGACY_HOME_SUBDIRECTORY)
            .join(CACHE_FILE_NAME),
    )
}

/// Move a pre-rename cache into the canonical home, then remove the legacy
/// directory if nothing else is left in it.
///
/// Best-effort and idempotent: every step is allowed to fail silently, and
/// the caller falls back to an empty cache exactly as it would for a missing
/// file. Keeping the dismissed-version list is the only reason to bother —
/// losing it would re-nag the user about a release they already dismissed.
fn migrate_legacy_cache() {
    let (Some(legacy), Some(current)) = (legacy_cache_path(), cache_path()) else {
        return;
    };
    if !legacy.is_file() {
        return;
    }
    if !current.is_file() {
        if let Some(parent) = current.parent() {
            if std::fs::create_dir_all(parent).is_err() {
                return;
            }
        }
        if std::fs::rename(&legacy, &current).is_err() {
            return;
        }
    }
    // The rename already took the source, or a canonical cache was already
    // present and wins. Only the latter path still has a stale copy to remove.
    let _ = std::fs::remove_file(&legacy);
    if let Some(parent) = legacy.parent() {
        let _ = std::fs::remove_dir(parent);
    }
}

// ── HTTP fetch (shared with the `update` subcommand) ─────────────────────

/// Resolve the latest release for the saved channel.
///
/// Delegates to [`crate::release_source::resolve_latest`]: for stable, the
/// version pinned in the installer (the source `install.sh` itself uses),
/// then the GitHub releases API (with `GH_TOKEN` / `GITHUB_TOKEN` when set),
/// then the releases feed. Tags that don't start with the channel's prefix
/// (Swift port, lume, SDK releases) and drafts are ignored; stable accepts
/// only plain `x.y.z`.
///
/// Returns the bare version string (e.g. `"0.1.4"`) on success. The error
/// distinguishes a GitHub API rate limit from a real network failure.
pub fn fetch_latest_version() -> Result<String, crate::release_source::FetchError> {
    let channel =
        crate::release_channel::selected().map_err(crate::release_source::FetchError::Other)?;
    fetch_latest_version_for(channel)
}

pub fn fetch_latest_version_for(
    channel: crate::release_channel::ReleaseChannel,
) -> Result<String, crate::release_source::FetchError> {
    if let Some(owner) = crate::updater::update_owner() {
        return Err(crate::release_source::FetchError::Other(owner.guidance()));
    }
    crate::release_source::resolve_latest(
        &crate::release_source::UreqClient::new(),
        &crate::release_source::Endpoints::default(),
        channel,
        crate::release_source::token_from_env().as_deref(),
    )
}

/// Pull the highest non-draft `cua-driver-rs-v*` tag out of the parsed
/// releases response. Split out so unit tests can feed in canned JSON
/// without hitting the network. Pre-release flag is intentionally
/// ignored — see `fetch_latest_version` doc-comment.
#[cfg(test)]
pub(crate) fn pick_latest_release(
    body: &serde_json::Value,
    channel: crate::release_channel::ReleaseChannel,
) -> Option<String> {
    pick_latest_release_excluding(body, channel, &[])
}

/// [`pick_latest_release`] that also skips withdrawn versions (bare, e.g.
/// `"0.28.3"`), as the installer does.
pub(crate) fn pick_latest_release_excluding(
    body: &serde_json::Value,
    channel: crate::release_channel::ReleaseChannel,
    withdrawn: &[String],
) -> Option<String> {
    let releases = body.as_array()?;
    let mut versions: Vec<semver::Version> = releases
        .iter()
        .filter_map(|r| {
            let tag = r.get("tag_name")?.as_str()?;
            let bare = tag.strip_prefix(tag_prefix(channel))?;
            if r.get("draft").and_then(|d| d.as_bool()).unwrap_or(false) {
                return None;
            }
            let version = semver::Version::parse(bare).ok()?;
            if withdrawn.iter().any(|w| w == bare) {
                return None;
            }
            match channel {
                crate::release_channel::ReleaseChannel::Stable
                    if !version.pre.is_empty() || !version.build.is_empty() =>
                {
                    return None
                }
                crate::release_channel::ReleaseChannel::Nightly
                    if !is_canonical_nightly(&version) =>
                {
                    return None
                }
                _ => {}
            }
            Some(version)
        })
        .collect();
    versions.sort();
    versions.last().map(|v| v.to_string())
}

pub(crate) fn tag_prefix(channel: crate::release_channel::ReleaseChannel) -> &'static str {
    match channel {
        crate::release_channel::ReleaseChannel::Stable => RELEASE_TAG_PREFIX,
        crate::release_channel::ReleaseChannel::Nightly => NIGHTLY_RELEASE_TAG_PREFIX,
    }
}

fn is_canonical_nightly(version: &semver::Version) -> bool {
    let parts: Vec<&str> = version.pre.as_str().split('.').collect();
    parts.len() == 3
        && parts[0] == "nightly"
        && parts[1].len() == 8
        && parts[1].bytes().all(|byte| byte.is_ascii_digit())
        && parts[2].parse::<u64>().map(|run| run > 0).unwrap_or(false)
        && version.build.is_empty()
}

// ── Time helpers ─────────────────────────────────────────────────────────

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Render a unix timestamp as `YYYY-MM-DDTHH:MM:SSZ`. Mirrors the
/// telemetry module's formatter so the on-disk cache file stays
/// human-readable without dragging in `chrono`.
pub(crate) fn iso8601(unix_secs: u64) -> String {
    let (year, month, day, hour, minute, second) = civil_from_unix(unix_secs);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn civil_from_unix(unix_secs: u64) -> (i32, u32, u32, u32, u32, u32) {
    let days = (unix_secs / 86_400) as i64;
    let secs_of_day = (unix_secs % 86_400) as u32;
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant's civil_from_days, shifted to 0000-03-01 era epoch.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (y + if m <= 2 { 1 } else { 0 }) as i32;
    (year, m, d, hour, minute, second)
}

// ── Tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env_vars::Overrides;

    #[test]
    fn pacman_managed_check_ignores_upstream_cache_and_channel() {
        with_isolated_home(|home| {
            write_cache(&VersionCache {
                latest_version: Some("999.0.0".into()),
                last_checked_unix: Some(unix_now()),
                ..Default::default()
            })
            .unwrap();
            std::fs::write(
                home.join(format!(".{}", crate::bundle::state_namespace()))
                    .join("release-channel"),
                "invalid-channel\n",
            )
            .unwrap();
            let before = std::fs::read(cache_path().unwrap()).unwrap();
            for no_cache in [false, true] {
                let state = check_update_state_with_owner(
                    no_cache,
                    Some(crate::updater::UpdateOwner::Pacman),
                );
                assert!(!state.update_available);
                assert!(!state.cache_hit);
                assert!(state.latest_version.is_none());
                assert!(state.selected_channel.is_none());
                assert!(state.install_command.is_none());
                assert!(state.release_notes_url.is_none());
                assert!(state.error.unwrap().contains("sudo pacman -Syu"));
                assert_eq!(std::fs::read(cache_path().unwrap()).unwrap(), before);
            }
        });
    }

    /// Redirect `HOME` / `USERPROFILE` to a fresh temp dir for the body
    /// of `f`, then restore. Ensures the cache file lives in an isolated
    /// directory and never touches the developer's real
    /// `~/.cua-driver/version_check.json`.
    fn with_isolated_home<R>(f: impl FnOnce(&std::path::Path) -> R) -> R {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut env = Overrides::new();
        env.set("HOME", tmp.path())
            .set("USERPROFILE", tmp.path())
            .unset("CUA_DRIVER_RS_HOME");
        f(tmp.path())
    }

    // ── is_newer ────────────────────────────────────────────────────────

    #[test]
    fn is_newer_recognises_minor_bump_past_double_digit() {
        // 0.2.0 > 0.1.99 — naive lexicographic compare would fail here.
        assert!(is_newer("0.2.0", "0.1.99"));
    }

    #[test]
    fn channel_mismatch_is_available_even_when_target_version_is_lower() {
        use crate::release_channel::ReleaseChannel::{Nightly, Stable};
        assert!(update_is_available(
            "0.19.3",
            "0.19.4-nightly.20260812.42",
            Some(Nightly),
            Stable,
        ));
        assert!(!update_is_available(
            "0.19.3",
            "0.19.4",
            Some(Stable),
            Stable,
        ));
    }

    #[test]
    fn is_newer_returns_false_for_unparseable_input() {
        // Garbage in → false out. Better to miss a real update than nag
        // about a phantom one.
        assert!(!is_newer("not-a-version", "0.1.3"));
        assert!(!is_newer("0.1.4", "broken"));
    }

    // ── Cache round-trip ────────────────────────────────────────────────

    #[test]
    fn cache_lands_in_the_canonical_home() {
        with_isolated_home(|home| {
            write_cache(&VersionCache::default()).expect("write_cache");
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

            let migrated = read_cache().expect("read_cache");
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

            assert!(read_cache().is_none());
            assert!(legacy_cache.is_file());
            let preserved = std::fs::read_to_string(legacy_cache).unwrap();
            assert_eq!(preserved, legacy_json);
        });
    }

    // ── Stale-cache invalidation ────────────────────────────────────────

    fn seeded(now: u64, age: u64, latest: &str, built_by: Option<&str>) -> VersionCache {
        VersionCache {
            last_checked_unix: Some(now - age),
            last_checked_at: Some(iso8601(now - age)),
            latest_version: Some(latest.into()),
            channel: Some("stable".into()),
            checked_by_version: built_by.map(Into::into),
            dismissed_versions: vec![],
        }
    }

    #[test]
    fn result_cache_is_usable_only_when_young_and_from_this_build() {
        use crate::release_channel::ReleaseChannel::Stable;
        let now = 1_800_000_000;
        // Young, same build: usable.
        assert!(cache_is_usable(
            &seeded(now, 60, "0.34.0", Some("0.33.0")),
            now,
            "0.33.0",
            Stable
        ));
        // Older than the 1h TTL: refresh (the 20h cache of #4755 is gone).
        assert!(!cache_is_usable(
            &seeded(now, 2 * 3600, "0.34.0", Some("0.33.0")),
            now,
            "0.33.0",
            Stable
        ));
        // Written by another build, e.g. before an install replaced the binary.
        assert!(!cache_is_usable(
            &seeded(now, 60, "0.33.4", Some("0.33.0")),
            now,
            "0.34.0",
            Stable
        ));
        // Legacy cache with no build recorded.
        assert!(!cache_is_usable(
            &seeded(now, 60, "0.33.4", None),
            now,
            "0.33.4",
            Stable
        ));
        // Clearly stale: "latest" is older than the running version.
        assert!(!cache_is_usable(
            &seeded(now, 60, "0.33.4", Some("0.34.0")),
            now,
            "0.34.0",
            Stable
        ));
        // Clock skew: a timestamp from the future is not fresh.
        let mut future = seeded(now, 0, "0.34.0", Some("0.33.0"));
        future.last_checked_unix = Some(now + 3600);
        assert!(!cache_is_usable(&future, now, "0.33.0", Stable));
        // Wrong channel.
        assert!(!cache_is_usable(
            &seeded(now, 60, "0.34.0", Some("0.33.0")),
            now,
            "0.33.0",
            crate::release_channel::ReleaseChannel::Nightly
        ));
    }

    /// #4755: a young cache written by the build this one replaced must not
    /// answer, not even when the lookup fails.
    #[test]
    fn a_cache_from_another_build_is_refreshed_and_never_a_fallback() {
        with_isolated_home(|_| {
            write_cache(&seeded(unix_now(), 600, "999.0.0", Some("0.33.4"))).unwrap();
            let state = check_update_state_with_fetch(false, None, |_| {
                Err(crate::release_source::FetchError::Other("offline".into()))
            });
            assert!(state.latest_version.is_none() && !state.cache_hit);
            assert_eq!(state.error.as_deref(), Some("offline"));

            let current = env!("CARGO_PKG_VERSION");
            let state = check_update_state_with_fetch(false, None, |_| Ok(current.into()));
            assert_eq!(state.latest_version.as_deref(), Some(current));
            assert!(!state.cache_hit && !state.update_available);
            let refreshed = read_cache().unwrap();
            assert_eq!(refreshed.checked_by_version.as_deref(), Some(current));
        });
    }

    #[test]
    fn failed_lookup_reports_its_error_next_to_the_cached_version() {
        with_isolated_home(|_| {
            let current = env!("CARGO_PKG_VERSION");
            let channel = crate::release_channel::selected().unwrap();
            let mut cache = seeded(unix_now(), 60, current, Some(current));
            cache.channel = Some(channel.as_str().into());
            write_cache(&cache).unwrap();

            // `--no-cache` skips the young cache, and the lookup fails.
            let state = check_update_state_with_fetch(true, None, |_| {
                Err(crate::release_source::FetchError::Other(
                    "no matching release found".into(),
                ))
            });
            assert_eq!(state.latest_version.as_deref(), Some(current));
            assert!(state.cache_hit);
            assert_eq!(state.error.as_deref(), Some("no matching release found"));

            // A plain cache hit never looks upstream and is not an error.
            let state = check_update_state_with_fetch(false, None, |_| {
                panic!("a usable cache must not fetch")
            });
            assert!(state.cache_hit);
            assert!(state.error.is_none());
        });
    }

    #[test]
    fn invalidate_cache_drops_the_result_and_keeps_dismissals() {
        with_isolated_home(|_| {
            let now = unix_now();
            let mut cache = seeded(now, 60, "0.33.4", Some("0.33.4"));
            cache.dismissed_versions = vec!["0.33.4".into()];
            write_cache(&cache).unwrap();
            invalidate_cache();
            let after = read_cache().unwrap();
            assert!(after.latest_version.is_none());
            assert!(after.last_checked_unix.is_none());
            assert!(after.checked_by_version.is_none());
            assert_eq!(after.dismissed_versions, vec!["0.33.4".to_owned()]);
            assert!(!cache_is_usable(
                &after,
                now,
                "0.33.4",
                crate::release_channel::ReleaseChannel::Stable
            ));
        });
    }

    #[test]
    fn pick_latest_release_excluding_skips_withdrawn_versions() {
        let body = serde_json::json!([
            {"tag_name": "cua-driver-rs-v0.30.0", "draft": false},
            {"tag_name": "cua-driver-rs-v0.29.0", "draft": false},
        ]);
        let latest = pick_latest_release_excluding(
            &body,
            crate::release_channel::ReleaseChannel::Stable,
            &["0.30.0".to_owned()],
        );
        assert_eq!(latest.as_deref(), Some("0.29.0"));
    }

    // ── pick_latest_release ─────────────────────────────────────────────

    #[test]
    fn pick_latest_release_filters_swift_port_tags() {
        // Releases JSON contains both Swift-port tags and Rust-port tags;
        // only the Rust-port (`cua-driver-rs-v*`) tags must be considered.
        let body = serde_json::json!([
            {"tag_name": "cua-driver-v0.9.0", "draft": false, "prerelease": false},
            {"tag_name": "cua-driver-rs-v0.1.4", "draft": false, "prerelease": false},
            {"tag_name": "cua-driver-rs-v0.1.3", "draft": false, "prerelease": false},
            {"tag_name": "cua-driver-v9.9.9", "draft": false, "prerelease": false},
        ]);
        assert_eq!(
            pick_latest_release(&body, crate::release_channel::ReleaseChannel::Stable).as_deref(),
            Some("0.1.4")
        );
    }

    #[test]
    fn pick_latest_release_skips_drafts_but_accepts_prereleases() {
        // Drafts are always skipped. Pre-releases are accepted — every
        // cua-driver-rs release on `trycua/cua` is published as a
        // pre-release while the project is pre-1.0, so filtering them
        // out left the check finding zero candidates.
        let body = serde_json::json!([
            {"tag_name": "cua-driver-rs-v0.2.0", "draft": true,  "prerelease": false},
            {"tag_name": "cua-driver-rs-v0.1.5", "draft": false, "prerelease": true},
            {"tag_name": "cua-driver-rs-v0.1.4", "draft": false, "prerelease": false},
        ]);
        assert_eq!(
            pick_latest_release(&body, crate::release_channel::ReleaseChannel::Stable).as_deref(),
            Some("0.1.5")
        );
    }

    #[test]
    fn pick_latest_release_rejects_every_nightly_shape() {
        let body = serde_json::json!([
            {
                "tag_name": "nightly-cua-driver-rs-v0.2.1-nightly.20260812.42",
                "draft": false,
                "prerelease": true
            },
            {
                "tag_name": "cua-driver-rs-v0.2.1-nightly.20260812.42",
                "draft": false,
                "prerelease": true
            },
            {"tag_name": "cua-driver-rs-v0.2.0", "draft": false, "prerelease": true},
        ]);
        assert_eq!(
            pick_latest_release(&body, crate::release_channel::ReleaseChannel::Stable).as_deref(),
            Some("0.2.0")
        );
    }

    #[test]
    fn nightly_discovery_rejects_stable_and_wrong_prefix_tags() {
        let body = serde_json::json!([
            {"tag_name": "cua-driver-rs-v9.9.9", "draft": false},
            {"tag_name": "cua-driver-rs-v0.20.0-nightly.20260812.99", "draft": false},
            {"tag_name": "nightly-cua-driver-rs-v0.20.0-nightly.20260812.42", "draft": false},
            {"tag_name": "nightly-cua-driver-rs-v0.20.0-nightly.20260812.7", "draft": false}
        ]);
        assert_eq!(
            pick_latest_release(&body, crate::release_channel::ReleaseChannel::Nightly).as_deref(),
            Some("0.20.0-nightly.20260812.42")
        );
    }

    #[test]
    fn iso8601_round_trips_against_known_unix_timestamp() {
        // 2023-11-14T22:13:20Z = 1_700_000_000 unix seconds.
        assert_eq!(iso8601(1_700_000_000), "2023-11-14T22:13:20Z");
    }
}
