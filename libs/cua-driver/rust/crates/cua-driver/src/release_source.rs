// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Resolves "what is the latest Cua Driver release?" without depending on the
//! rate-limited GitHub REST API.
//!
//! The installer (`https://cua.ai/driver/install.sh`, which delegates to
//! `_install-rust.sh`) installs a stable version it carries as a constant. The
//! release workflow advances that constant only after every release asset is
//! public. Update discovery reads the same constant, so it and the installer
//! agree by construction.
//!
//! | channel | order |
//! |---------|-------|
//! | stable  | installer's baked version, then the releases API, then the releases feed |
//! | nightly | releases API, then the releases feed |
//!
//! The API call carries `GH_TOKEN` / `GITHUB_TOKEN` when one is set, and only
//! ever to `api.github.com`. The feed has no API quota but lists only the ten
//! newest releases of the whole monorepo, so it comes last.

use std::fmt;
use std::time::Duration;

use crate::clock::{iso8601, unix_now};
use crate::release_channel::ReleaseChannel;

/// Pages of 100 releases to walk before giving up. The monorepo interleaves
/// several products, so the newest `cua-driver-rs-v*` tag is not always on the
/// first page. The installer uses the same bound.
const MAX_API_PAGES: usize = 10;
const API_PAGE_SIZE: usize = 100;

const HTTP_TIMEOUT: Duration = Duration::from_secs(4);

const BAKED_VERSION_KEY: &str = "CUA_DRIVER_RS_BAKED_VERSION=";
const WITHDRAWN_VERSIONS_KEY: &str = "CUA_DRIVER_RS_WITHDRAWN_VERSIONS=";

/// Where to look; tests use their own.
#[derive(Clone, Copy)]
struct Endpoints<'a> {
    /// The installer script that carries the baked stable version.
    installer_script: &'a str,
    /// Lists releases, newest first.
    releases_api: &'a str,
    /// Atom feed of the newest releases, served outside the REST API.
    releases_feed: &'a str,
}

const PUBLISHED: Endpoints<'static> = Endpoints {
    installer_script: "https://cua.ai/driver/_install-rust.sh",
    releases_api: "https://api.github.com/repos/trycua/cua/releases",
    releases_feed: "https://github.com/trycua/cua/releases.atom",
};

/// The latest version in `channel`, without its tag prefix.
pub(crate) fn latest(channel: ReleaseChannel) -> Result<String, FetchError> {
    let token = token_from_env();
    resolve_latest(&UreqClient::new(), PUBLISHED, channel, token.as_deref())
}

/// `GH_TOKEN` wins over `GITHUB_TOKEN`, matching the GitHub CLI and the
/// installer. Empty values count as unset.
fn token_from_env() -> Option<String> {
    ["GH_TOKEN", "GITHUB_TOKEN"].iter().find_map(|name| {
        crate::env_vars::var(name)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    })
}

// ── Errors ───────────────────────────────────────────────────────────────

/// Why a release lookup failed. A spent API quota is not a network failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError {
    /// The GitHub REST API refused the request because its quota is spent.
    RateLimited {
        /// Requests per hour, when reported.
        limit: Option<u64>,
        reset_unix: Option<u64>,
        /// Whether the rejected request carried a token.
        authenticated: bool,
    },
    /// DNS, connect, TLS or timeout.
    Network { host: String, detail: String },
    /// The server answered but the answer was unusable.
    Other(String),
}

impl FetchError {
    fn network(url: &str, detail: String) -> Self {
        Self::Network {
            host: host_of(url),
            detail,
        }
    }

    /// The error as text, relative to `now` (unix seconds).
    fn describe(&self, now: u64) -> String {
        match self {
            Self::RateLimited {
                limit,
                reset_unix,
                authenticated,
            } => {
                let (who, advice) = if *authenticated {
                    (
                        "authenticated",
                        "Wait for the reset, or run the installer directly: \
                         curl -fsSL https://cua.ai/driver/install.sh | bash",
                    )
                } else {
                    (
                        "unauthenticated",
                        "Set GITHUB_TOKEN or GH_TOKEN to use your own quota.",
                    )
                };
                let quota = limit.map_or_else(
                    || who.to_owned(),
                    |limit| format!("{limit} requests/hour, {who}"),
                );
                let reset = reset_unix.map_or_else(
                    || "The reset time was not reported.".to_owned(),
                    |reset| {
                        let left = relative_time(reset, now);
                        format!("Resets at {} ({left}).", iso8601(reset))
                    },
                );
                format!("GitHub API rate limit exceeded ({quota}). {reset} {advice}")
            }
            Self::Network { host, detail } => format!(
                "Could not reach {host}: {detail}. Check your network, DNS, proxy or TLS \
                 settings and try again."
            ),
            Self::Other(message) => message.clone(),
        }
    }
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.describe(unix_now()))
    }
}

fn relative_time(target: u64, now: u64) -> String {
    let seconds = target.saturating_sub(now);
    let minutes = seconds.div_ceil(60);
    match seconds {
        0 => "now".to_owned(),
        1..90 => format!("in {seconds} s"),
        90..5400 => format!("in {minutes} min"),
        _ => format!("in {} h {} min", minutes / 60, minutes % 60),
    }
}

fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', '?']).next().unwrap_or(url).to_owned()
}

// ── HTTP ─────────────────────────────────────────────────────────────────

/// A completed HTTP exchange, whatever its status.
#[derive(Debug, Clone)]
struct HttpResponse {
    status: u16,
    /// Header names are lowercased.
    headers: Vec<(String, String)>,
    body: String,
}

impl HttpResponse {
    fn header(&self, name: &str) -> Option<&str> {
        let (_, value) = self.headers.iter().find(|(key, _)| key == name)?;
        Some(value.trim())
    }

    fn number(&self, name: &str) -> Option<u64> {
        self.header(name)?.parse().ok()
    }

    fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

trait HttpClient {
    /// GET `url`, with `bearer` as its authorization when set. An error is a
    /// transport failure, never a status.
    fn get(&self, url: &str, accept: &str, bearer: Option<&str>) -> Result<HttpResponse, String>;

    /// The body of a successful, unauthenticated GET.
    fn text(&self, url: &str, accept: &str) -> Result<String, FetchError> {
        let response = self
            .get(url, accept, None)
            .map_err(|detail| FetchError::network(url, detail))?;
        if response.is_success() {
            return Ok(response.body);
        }
        Err(FetchError::Other(format!(
            "{} returned HTTP {}",
            host_of(url),
            response.status
        )))
    }
}

struct UreqClient {
    agent: ureq::Agent,
}

impl UreqClient {
    fn new() -> Self {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(HTTP_TIMEOUT))
            // The status is classified here, rate limits above all.
            .http_status_as_error(false)
            .build()
            .new_agent();
        Self { agent }
    }
}

impl HttpClient for UreqClient {
    fn get(&self, url: &str, accept: &str, bearer: Option<&str>) -> Result<HttpResponse, String> {
        let mut request = self.agent.get(url).header("Accept", accept).header(
            "User-Agent",
            concat!("cua-driver-rs/", env!("CARGO_PKG_VERSION")),
        );
        if let Some(token) = bearer {
            request = request.header("Authorization", &format!("Bearer {token}"));
        }
        let response = request.call().map_err(|error| error.to_string())?;
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                Some((
                    name.as_str().to_ascii_lowercase(),
                    value.to_str().ok()?.to_owned(),
                ))
            })
            .collect();
        let body = response
            .into_body()
            .read_to_string()
            .map_err(|error| error.to_string())?;
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

// ── Resolution ───────────────────────────────────────────────────────────

/// The version one source names, if it lists any.
type Found = Result<Option<String>, FetchError>;

fn resolve_latest(
    http: &dyn HttpClient,
    endpoints: Endpoints,
    channel: ReleaseChannel,
    token: Option<&str>,
) -> Result<String, FetchError> {
    let mut errors = Vec::new();
    let mut withdrawn = Vec::new();
    let mut failed = |source: &str, error: FetchError| {
        tracing::debug!(target: "cua_driver::release_source", "{source} lookup failed: {error:?}");
        errors.push(error);
    };

    if channel == ReleaseChannel::Stable {
        match http.text(endpoints.installer_script, "text/plain") {
            Ok(script) => {
                let pin = parse_installer_pin(&script);
                withdrawn = pin.withdrawn;
                // Same rule as the installer: a baked version that is not
                // withdrawn is the latest stable release.
                if let Some(baked) = pin.baked.filter(|baked| !withdrawn.contains(baked)) {
                    return Ok(baked);
                }
            }
            Err(error) => failed("installer", error),
        }
    }

    let api = || latest_in_api(http, endpoints, channel, token, &withdrawn);
    let feed = || {
        let feed = http.text(endpoints.releases_feed, "application/atom+xml")?;
        Ok(newest(feed_tags(&feed), channel, &withdrawn))
    };
    let sources: [(&str, &dyn Fn() -> Found); 2] =
        [("releases API", &api), ("releases feed", &feed)];
    for (source, look) in sources {
        match look() {
            Ok(Some(version)) => return Ok(version),
            Ok(None) => failed(
                source,
                FetchError::Other(format!(
                    "no matching {}* release found",
                    channel.tag_prefix()
                )),
            ),
            Err(error) => failed(source, error),
        }
    }

    // Report the first error that explains the failure best: a network error
    // only when nothing was reachable.
    Err(errors
        .into_iter()
        .min_by_key(|error| match error {
            FetchError::RateLimited { .. } => 0,
            FetchError::Other(_) => 1,
            FetchError::Network { .. } => 2,
        })
        .expect("every source failed"))
}

/// The newest version of `channel` among release tags of every product.
fn newest<'a>(
    tags: impl IntoIterator<Item = &'a str>,
    channel: ReleaseChannel,
    withdrawn: &[String],
) -> Option<String> {
    tags.into_iter()
        .filter_map(|tag| tag.strip_prefix(channel.tag_prefix()))
        .filter(|version| ReleaseChannel::from_version(version) == Some(channel))
        .filter(|version| !withdrawn.iter().any(|withdrawn| withdrawn == version))
        .filter_map(|version| semver::Version::parse(version).ok())
        .max()
        .map(|version| version.to_string())
}

#[derive(Debug, Default, PartialEq, Eq)]
struct InstallerPin {
    baked: Option<String>,
    withdrawn: Vec<String>,
}

/// Read the two sentinel assignments out of `_install-rust.sh`:
///
/// ```text
/// CUA_DRIVER_RS_BAKED_VERSION="0.34.0" # published-installer-version
/// CUA_DRIVER_RS_WITHDRAWN_VERSIONS="0.28.3" # withdrawn-installer-versions
/// ```
///
/// Only a bare assignment at the start of a line counts, not a comment or an
/// expansion such as `"${CUA_DRIVER_RS_BAKED_VERSION#v}"`.
fn parse_installer_pin(script: &str) -> InstallerPin {
    fn quoted(rest: &str) -> Option<&str> {
        Some(rest.strip_prefix('"')?.split_once('"')?.0)
    }
    let mut pin = InstallerPin::default();
    for line in script.lines() {
        if let Some(rest) = line.strip_prefix(BAKED_VERSION_KEY) {
            pin.baked = quoted(rest)
                .map(|value| value.trim_start_matches('v').to_owned())
                .filter(|value| {
                    ReleaseChannel::from_version(value) == Some(ReleaseChannel::Stable)
                });
        } else if let Some(rest) = line.strip_prefix(WITHDRAWN_VERSIONS_KEY) {
            let versions = quoted(rest).unwrap_or_default().split_whitespace();
            pin.withdrawn = versions.map(str::to_owned).collect();
        }
    }
    pin
}

fn latest_in_api(
    http: &dyn HttpClient,
    endpoints: Endpoints,
    channel: ReleaseChannel,
    mut token: Option<&str>,
    withdrawn: &[String],
) -> Found {
    for page in 1..=MAX_API_PAGES {
        let url = format!(
            "{}?per_page={API_PAGE_SIZE}&page={page}",
            endpoints.releases_api
        );
        let response = api_get(http, &url, &mut token)?;
        let body: serde_json::Value = serde_json::from_str(&response.body)
            .map_err(|error| FetchError::Other(format!("JSON parse error: {error}")))?;
        let releases = body.as_array().map_or(&[][..], Vec::as_slice);
        // Every release is published as a pre-release, so only drafts are out.
        let tags = releases
            .iter()
            .filter(|release| release["draft"] != true)
            .filter_map(|release| release["tag_name"].as_str());
        if let Some(version) = newest(tags, channel, withdrawn) {
            return Ok(Some(version));
        }
        if releases.len() < API_PAGE_SIZE {
            break;
        }
    }
    Ok(None)
}

/// GET from the REST API, classifying rate limits. A rejected token (401) is
/// dropped: a stale `GITHUB_TOKEN` must not be worse than none.
fn api_get(
    http: &dyn HttpClient,
    url: &str,
    token: &mut Option<&str>,
) -> Result<HttpResponse, FetchError> {
    let get = |token| {
        http.get(url, "application/vnd.github+json", token)
            .map_err(|detail| FetchError::network(url, detail))
    };
    let mut response = get(*token)?;
    if response.status == 401 && token.is_some() {
        tracing::debug!(target: "cua_driver::release_source",
                        "GitHub rejected the token; retrying unauthenticated");
        *token = None;
        response = get(None)?;
    }
    if response.is_success() {
        return Ok(response);
    }
    // A 403 is a rate limit only when it says so: a spent quota, a
    // `retry-after` for secondary limits, or the message.
    let retry_after = response.number("retry-after");
    let limited = response.status == 429
        || response.status == 403
            && (response.header("x-ratelimit-remaining") == Some("0")
                || retry_after.is_some()
                || response.body.to_ascii_lowercase().contains("rate limit"));
    Err(if limited {
        FetchError::RateLimited {
            limit: response.number("x-ratelimit-limit"),
            reset_unix: response
                .number("x-ratelimit-reset")
                .or_else(|| retry_after.map(|seconds| unix_now() + seconds)),
            authenticated: token.is_some(),
        }
    } else {
        FetchError::Other(format!("GitHub API returned HTTP {}", response.status))
    })
}

/// Tag names from `<link ... href=".../releases/tag/<tag>"/>` entries.
fn feed_tags(feed: &str) -> impl Iterator<Item = &str> {
    feed.split("/releases/tag/")
        .skip(1)
        .filter_map(|rest| rest.split(['"', '\'', '<', '&']).next())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use ReleaseChannel::{Nightly, Stable};

    /// Scripted HTTP client. Responses are keyed by URL prefix; every call is
    /// recorded with the bearer token it carried.
    #[derive(Default)]
    struct MockHttp {
        routes: Vec<(String, Result<HttpResponse, String>)>,
        calls: RefCell<Vec<(String, Option<String>)>>,
    }

    impl MockHttp {
        fn route(mut self, prefix: &str, response: Result<HttpResponse, String>) -> Self {
            self.routes.push((prefix.to_owned(), response));
            self
        }
        fn calls_to(&self, prefix: &str) -> Vec<Option<String>> {
            self.calls
                .borrow()
                .iter()
                .filter(|(url, _)| url.starts_with(prefix))
                .map(|(_, token)| token.clone())
                .collect()
        }
    }

    impl HttpClient for MockHttp {
        fn get(
            &self,
            url: &str,
            _accept: &str,
            bearer: Option<&str>,
        ) -> Result<HttpResponse, String> {
            self.calls
                .borrow_mut()
                .push((url.to_owned(), bearer.map(str::to_owned)));
            self.routes
                .iter()
                .find(|(prefix, _)| url.starts_with(prefix))
                .map(|(_, response)| response.clone())
                .unwrap_or_else(|| Err(format!("no route for {url}")))
        }
    }

    const SCRIPT: &str = "https://scripts.test/_install-rust.sh";
    const API: &str = "https://api.test/repos/trycua/cua/releases";
    const FEED: &str = "https://feed.test/releases.atom";

    fn endpoints() -> Endpoints<'static> {
        Endpoints {
            installer_script: SCRIPT,
            releases_api: API,
            releases_feed: FEED,
        }
    }

    fn ok(body: &str) -> Result<HttpResponse, String> {
        Ok(HttpResponse {
            status: 200,
            headers: vec![],
            body: body.to_owned(),
        })
    }

    fn status(code: u16, headers: &[(&str, &str)], body: &str) -> Result<HttpResponse, String> {
        Ok(HttpResponse {
            status: code,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: body.to_owned(),
        })
    }

    fn rate_limited() -> Result<HttpResponse, String> {
        status(
            403,
            &[
                ("x-ratelimit-limit", "60"),
                ("x-ratelimit-remaining", "0"),
                ("x-ratelimit-reset", "1791298445"),
            ],
            r#"{"message":"API rate limit exceeded for 1.2.3.4."}"#,
        )
    }

    fn installer_script(baked: &str, withdrawn: &str) -> String {
        format!(
            "#!/bin/bash\n# prose mentioning CUA_DRIVER_RS_BAKED_VERSION=\"9.9.9\"\n\
             # ~~~ BAKED_VERSION ~~~\n\
             CUA_DRIVER_RS_BAKED_VERSION=\"{baked}\" # published-installer-version\n\
             # ~~~ END ~~~\n\
             CUA_DRIVER_RS_WITHDRAWN_VERSIONS=\"{withdrawn}\" # withdrawn-installer-versions\n\
             TAG=\"${{TAG_PREFIX}}${{CUA_DRIVER_RS_BAKED_VERSION#v}}\"\n"
        )
    }

    fn releases_json(tags: &[&str]) -> String {
        serde_json::Value::Array(
            tags.iter()
                .map(|tag| serde_json::json!({"tag_name": tag, "draft": false, "prerelease": true}))
                .collect(),
        )
        .to_string()
    }

    fn feed_xml(tags: &[&str]) -> String {
        let entries: String = tags
            .iter()
            .map(|tag| {
                format!(
                    "<entry><link rel=\"alternate\" type=\"text/html\" \
                     href=\"https://github.com/trycua/cua/releases/tag/{tag}\"/>\
                     <title>{tag}</title></entry>"
                )
            })
            .collect();
        format!("<feed>{entries}</feed>")
    }

    #[test]
    fn stable_uses_the_installers_baked_version_without_touching_the_api() {
        let http = MockHttp::default()
            .route(SCRIPT, ok(&installer_script("0.34.0", "0.28.3")))
            .route(API, rate_limited());
        let latest = resolve_latest(&http, endpoints(), Stable, None).unwrap();
        assert_eq!(latest, "0.34.0");
        assert!(http.calls_to(API).is_empty(), "API must not be consulted");
    }

    #[test]
    fn baked_version_wins_over_a_newer_api_release() {
        // The installer would install 0.34.0; so must update discovery, even if
        // the API already lists a tag whose assets are not all public yet.
        let http = MockHttp::default()
            .route(SCRIPT, ok(&installer_script("0.34.0", "")))
            .route(API, ok(&releases_json(&["cua-driver-rs-v0.35.0"])));
        let latest = resolve_latest(&http, endpoints(), Stable, None).unwrap();
        assert_eq!(latest, "0.34.0");
    }

    #[test]
    fn withdrawn_baked_version_falls_back_to_the_api_and_skips_withdrawn_tags() {
        let http = MockHttp::default()
            .route(SCRIPT, ok(&installer_script("0.28.3", "0.28.3 0.30.0")))
            .route(
                API,
                ok(&releases_json(&[
                    "cua-driver-rs-v0.30.0",
                    "cua-driver-rs-v0.29.0",
                    "lume-v1.0.0",
                ])),
            );
        let latest = resolve_latest(&http, endpoints(), Stable, None).unwrap();
        assert_eq!(latest, "0.29.0");
    }

    #[test]
    fn rate_limited_api_is_reported_with_the_reset_time_not_as_a_network_error() {
        let http = MockHttp::default()
            .route(SCRIPT, Err("connection refused".into()))
            .route(API, rate_limited())
            .route(FEED, Err("connection refused".into()));
        let error = resolve_latest(&http, endpoints(), Stable, None).unwrap_err();
        assert_eq!(
            error,
            FetchError::RateLimited {
                limit: Some(60),
                reset_unix: Some(1_791_298_445),
                authenticated: false,
            }
        );
        let message = error.describe(1_791_298_445 - 600);
        assert!(message.contains("rate limit exceeded"), "{message}");
        assert!(
            message.contains("60 requests/hour, unauthenticated"),
            "{message}"
        );
        assert!(message.contains(&iso8601(1_791_298_445)), "{message}");
        assert!(message.contains("in 10 min"), "{message}");
        assert!(message.contains("GITHUB_TOKEN"), "{message}");
        assert!(!message.contains("Could not reach"), "{message}");
    }

    #[test]
    fn http_429_is_a_rate_limit_too() {
        let http =
            MockHttp::default().route(API, status(429, &[("retry-after", "30")], "slow down"));
        let error = latest_in_api(&http, endpoints(), Nightly, None, &[]).unwrap_err();
        assert!(
            matches!(
                error,
                FetchError::RateLimited {
                    reset_unix: Some(_),
                    ..
                }
            ),
            "{error:?}"
        );
    }

    #[test]
    fn plain_403_is_not_misreported_as_a_rate_limit() {
        let http = MockHttp::default().route(
            API,
            status(403, &[("x-ratelimit-remaining", "42")], "forbidden"),
        );
        let error = latest_in_api(&http, endpoints(), Nightly, None, &[]).unwrap_err();
        assert_eq!(
            error,
            FetchError::Other("GitHub API returned HTTP 403".into())
        );
    }

    #[test]
    fn real_network_failure_is_reported_as_could_not_reach() {
        let http = MockHttp::default()
            .route(SCRIPT, Err("dns error: no such host".into()))
            .route(API, Err("dns error: no such host".into()))
            .route(FEED, Err("tls handshake failed".into()));
        let error = resolve_latest(&http, endpoints(), Stable, None).unwrap_err();
        assert!(matches!(error, FetchError::Network { .. }), "{error:?}");
        let message = error.describe(0);
        assert!(message.starts_with("Could not reach "), "{message}");
        assert!(message.contains("DNS"), "{message}");
        assert!(!message.contains("rate limit"), "{message}");
    }

    #[test]
    fn token_is_sent_to_the_api_only_and_authenticated_limits_say_so() {
        let http = MockHttp::default()
            .route(SCRIPT, ok(&installer_script("0.28.3", "0.28.3")))
            .route(API, ok(&releases_json(&["cua-driver-rs-v0.34.0"])));
        let latest = resolve_latest(&http, endpoints(), Stable, Some("ghp_secret")).unwrap();
        assert_eq!(latest, "0.34.0");
        assert_eq!(http.calls_to(API), vec![Some("ghp_secret".to_owned())]);
        assert_eq!(
            http.calls_to(SCRIPT),
            vec![None],
            "token must never leave api host"
        );

        let limited = MockHttp::default().route(API, rate_limited());
        let error =
            latest_in_api(&limited, endpoints(), Nightly, Some("ghp_secret"), &[]).unwrap_err();
        assert!(
            matches!(
                error,
                FetchError::RateLimited {
                    authenticated: true,
                    ..
                }
            ),
            "{error:?}"
        );
        assert!(error.describe(0).contains("authenticated"));
    }

    #[test]
    fn rejected_token_is_retried_without_it() {
        let calls = RefCell::new(0);
        struct Flaky<'a>(&'a RefCell<i32>, String);
        impl HttpClient for Flaky<'_> {
            fn get(
                &self,
                _url: &str,
                _accept: &str,
                bearer: Option<&str>,
            ) -> Result<HttpResponse, String> {
                *self.0.borrow_mut() += 1;
                if bearer.is_some() {
                    status(401, &[], "Bad credentials")
                } else {
                    ok(&self.1)
                }
            }
        }
        let http = Flaky(&calls, releases_json(&["cua-driver-rs-v0.34.0"]));
        let found = latest_in_api(&http, endpoints(), Stable, Some("stale"), &[]).unwrap();
        assert_eq!(found.as_deref(), Some("0.34.0"));
        assert_eq!(*calls.borrow(), 2);
    }

    #[test]
    fn feed_is_the_fallback_when_installer_and_api_are_unavailable() {
        let http = MockHttp::default()
            .route(SCRIPT, status(503, &[], ""))
            .route(API, rate_limited())
            .route(
                FEED,
                ok(&feed_xml(&[
                    "nightly-lume-v0.6.2-nightly.20261006.37415690828",
                    "cua-driver-rs-v0.34.0",
                    "cua-driver-rs-v0.33.4",
                ])),
            );
        let latest = resolve_latest(&http, endpoints(), Stable, None).unwrap();
        assert_eq!(latest, "0.34.0");
    }

    #[test]
    fn nightly_never_reads_the_installer_pin() {
        let http = MockHttp::default()
            .route(SCRIPT, ok(&installer_script("0.34.0", "")))
            .route(
                API,
                ok(&releases_json(&[
                    "nightly-cua-driver-rs-v0.34.1-nightly.20261006.7",
                    "cua-driver-rs-v0.34.0",
                ])),
            );
        let latest = resolve_latest(&http, endpoints(), Nightly, None).unwrap();
        assert_eq!(latest, "0.34.1-nightly.20261006.7");
        assert!(http.calls_to(SCRIPT).is_empty());
    }

    #[test]
    fn api_walks_further_pages_until_a_match_appears() {
        let first_page: Vec<String> = (0..API_PAGE_SIZE)
            .map(|i| format!("lume-v1.0.{i}"))
            .collect();
        let first_page: Vec<&str> = first_page.iter().map(String::as_str).collect();
        let http = MockHttp::default()
            .route(
                &format!("{API}?per_page=100&page=1"),
                ok(&releases_json(&first_page)),
            )
            .route(
                &format!("{API}?per_page=100&page=2"),
                ok(&releases_json(&["cua-driver-rs-v0.20.0"])),
            );
        let found = latest_in_api(&http, endpoints(), Stable, None, &[]).unwrap();
        assert_eq!(found.as_deref(), Some("0.20.0"));
    }

    #[test]
    fn newest_reads_only_published_versions_of_its_channel() {
        let pick = |tags: &[&str], channel| newest(tags.iter().copied(), channel, &[]);
        let nightly = "nightly-cua-driver-rs-v0.20.0-nightly.20260812.";
        let tags = [
            "cua-driver-v9.9.9",
            "cua-driver-rs-v0.1.3",
            "cua-driver-rs-v0.1.10",
            "cua-driver-rs-v0.2.1-nightly.20260812.42",
            "cua-driver-rs-v0.2.1+build",
            &format!("{nightly}42"),
            &format!("{nightly}7"),
            "nightly-cua-driver-rs-v9.9.9",
        ];
        assert_eq!(pick(&tags, Stable).as_deref(), Some("0.1.10"));
        assert_eq!(
            pick(&tags, Nightly).as_deref(),
            Some("0.20.0-nightly.20260812.42")
        );
        assert_eq!(pick(&["cua-driver-v9.9.9"], Stable), None);
        let withdrawn = ["0.1.10".to_owned()];
        assert_eq!(newest(tags, Stable, &withdrawn).as_deref(), Some("0.1.3"));
    }

    #[test]
    fn the_api_skips_drafts_but_accepts_prereleases() {
        let body = serde_json::json!([
            {"tag_name": "cua-driver-rs-v0.2.0", "draft": true, "prerelease": false},
            {"tag_name": "cua-driver-rs-v0.1.5", "draft": false, "prerelease": true},
            {"tag_name": "cua-driver-rs-v0.1.4", "draft": false, "prerelease": false},
        ]);
        let http = MockHttp::default().route(API, ok(&body.to_string()));
        let found = latest_in_api(&http, endpoints(), Stable, None, &[]).unwrap();
        assert_eq!(found.as_deref(), Some("0.1.5"));
    }

    #[test]
    fn installer_pin_parser_ignores_comments_and_expansions() {
        let pin = parse_installer_pin(&installer_script("0.34.0", "0.28.3 0.30.1"));
        assert_eq!(pin.baked.as_deref(), Some("0.34.0"));
        assert_eq!(pin.withdrawn, vec!["0.28.3", "0.30.1"]);
        assert_eq!(
            parse_installer_pin(&installer_script("0.34.0-rc.1", "")).baked,
            None
        );
        assert_eq!(parse_installer_pin(&installer_script("", "")).baked, None);
        assert_eq!(
            parse_installer_pin("no sentinels here"),
            InstallerPin::default()
        );
    }

    /// Serve one canned HTTP response on localhost and return the base URL.
    fn serve_once(response: &'static str) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(response.as_bytes());
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn ureq_client_surfaces_a_403_with_its_rate_limit_headers() {
        let base = serve_once(
            "HTTP/1.1 403 Forbidden\r\ncontent-type: application/json\r\n\
             x-ratelimit-limit: 60\r\nx-ratelimit-remaining: 0\r\n\
             x-ratelimit-reset: 1791298445\r\ncontent-length: 44\r\n\r\n\
             {\"message\":\"API rate limit exceeded for ip\"}",
        );
        let endpoints = Endpoints {
            releases_api: &format!("{base}/repos/trycua/cua/releases"),
            ..endpoints()
        };
        let error = latest_in_api(&UreqClient::new(), endpoints, Nightly, None, &[]).unwrap_err();
        assert_eq!(
            error,
            FetchError::RateLimited {
                limit: Some(60),
                reset_unix: Some(1_791_298_445),
                authenticated: false,
            }
        );
    }

    #[test]
    fn ureq_client_reports_a_refused_connection_as_a_network_failure() {
        // Bind then drop to get a port nothing listens on.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let endpoints = Endpoints {
            installer_script: &format!("http://127.0.0.1:{port}/_install-rust.sh"),
            releases_api: &format!("http://127.0.0.1:{port}/releases"),
            releases_feed: &format!("http://127.0.0.1:{port}/releases.atom"),
        };
        let error = resolve_latest(&UreqClient::new(), endpoints, Stable, None).unwrap_err();
        assert!(matches!(error, FetchError::Network { .. }), "{error:?}");
        assert!(error.describe(0).starts_with("Could not reach 127.0.0.1:"));
    }

    #[test]
    fn relative_time_is_readable() {
        assert_eq!(relative_time(100, 200), "now");
        assert_eq!(relative_time(230, 200), "in 30 s");
        assert_eq!(relative_time(200 + 600, 200), "in 10 min");
        assert_eq!(relative_time(200 + 3 * 3600 + 60, 200), "in 3 h 1 min");
        assert_eq!(relative_time(200 + 4 * 3600 - 10, 200), "in 4 h 0 min");
    }

    #[test]
    fn token_env_prefers_gh_token_and_ignores_blank_values() {
        let mut env = crate::env_vars::Overrides::new();
        env.set("GH_TOKEN", "  ")
            .set("GITHUB_TOKEN", "from-github-token");
        assert_eq!(token_from_env().as_deref(), Some("from-github-token"));
        env.set("GH_TOKEN", "from-gh-token");
        assert_eq!(token_from_env().as_deref(), Some("from-gh-token"));
        env.unset("GH_TOKEN").unset("GITHUB_TOKEN");
        assert_eq!(token_from_env(), None);
    }
}
