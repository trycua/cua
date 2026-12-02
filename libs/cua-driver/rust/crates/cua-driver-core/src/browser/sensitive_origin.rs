// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Sensitive-origin class and the watch-mode presence gate.
//!
//! Watch mode pauses mutating browser tools while the live tab sits on a
//! sensitive origin and the trusted host reports that nobody has been at the
//! computer for [`WATCH_MODE_IDLE_BOUND`]. Observation keeps working, so the
//! person can see the tab when they return.
//!
//! The origin class is a closed, reviewed host list. It is matched against an
//! origin the driver already attested; nothing from a model or a tool argument
//! extends or narrows it.
//!
//! The idle clock comes only from the trusted host through
//! [`crate::consent::ProtectedConsentProvider::host_idle`]. The driver never
//! watches keyboard or mouse input itself. With no presence source, watch mode
//! is off and never pauses: it fails open.

use std::time::Duration;

use serde_json::json;

use super::refusal::{BrowserRefusal, BrowserRefusalCode};

/// How long the host may be idle before mutating tools pause on a sensitive
/// origin.
pub const WATCH_MODE_IDLE_BOUND: Duration = Duration::from_secs(120);

/// v1 sensitive hosts: web mail. A host matches when it equals an entry or is
/// a subdomain of one.
const SENSITIVE_HOSTS: &[&str] = &[
    "mail.google.com",
    "outlook.live.com",
    "outlook.office.com",
    "outlook.office365.com",
    "icloud.com",
    "mail.yahoo.com",
];

/// The matched sensitive host for an attested origin or URL, or `None`.
///
/// Only `http`/`https` URLs with a domain host can match. `about:`, opaque
/// origins, empty hosts and IP literals never do. Matching is on whole DNS
/// labels, so `not-gmail.com` or `mail.google.com.evil.test` never match.
pub fn sensitive_host(origin: &str) -> Option<&'static str> {
    let url = url::Url::parse(origin).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let url::Host::Domain(host) = url.host()? else {
        return None;
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    SENSITIVE_HOSTS.iter().copied().find(|sensitive| {
        host == *sensitive
            || host
                .strip_suffix(sensitive)
                .is_some_and(|prefix| prefix.ends_with('.'))
    })
}

/// Watch-mode decision for one mutating call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchMode {
    /// No trusted presence source: watch mode never pauses.
    Off,
    /// The host is present, or the origin is not sensitive.
    Active,
    /// The host has been idle past the bound on a sensitive origin.
    Paused {
        watch_origin: String,
        host_idle: Duration,
    },
}

/// Decide watch mode from the host idle time and the attested URLs this call
/// touches (the live document, plus the destination for a navigation).
/// `watch_origin` is the matched URL's origin, never its path or query.
pub fn evaluate<'a>(
    host_idle: Option<Duration>,
    urls: impl IntoIterator<Item = &'a str>,
) -> WatchMode {
    let Some(host_idle) = host_idle else {
        return WatchMode::Off;
    };
    if host_idle < WATCH_MODE_IDLE_BOUND {
        return WatchMode::Active;
    }
    urls.into_iter()
        .find(|url| sensitive_host(url).is_some())
        .and_then(|url| url::Url::parse(url).ok())
        .map_or(WatchMode::Active, |url| WatchMode::Paused {
            watch_origin: url.origin().ascii_serialization(),
            host_idle,
        })
}

/// The refusal a paused mutation returns. It is an ordinary browser refusal,
/// not a protocol error: the caller waits for the person instead of retrying.
pub(crate) fn presence_required(watch_origin: &str, host_idle: Duration) -> BrowserRefusal {
    BrowserRefusal::new(
        BrowserRefusalCode::BrowserWatchModePresenceRequired,
        "browser input is paused: this computer has been idle while the tab is on a sensitive \
         site. Observation still works; input resumes when the person returns",
    )
    .with_detail(json!({
        "watch_mode": "paused",
        "watch_origin": watch_origin,
        "host_idle_seconds": host_idle.as_secs(),
        "resume": "host_presence",
        "retryable": false,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mail_hosts_and_their_subdomains_are_sensitive() {
        assert_eq!(
            sensitive_host("https://mail.google.com"),
            Some("mail.google.com")
        );
        assert_eq!(
            sensitive_host("https://MAIL.Google.com."),
            Some("mail.google.com")
        );
        assert_eq!(sensitive_host("https://www.icloud.com"), Some("icloud.com"));
        assert_eq!(
            sensitive_host("http://outlook.office.com:8443"),
            Some("outlook.office.com")
        );
    }

    #[test]
    fn lookalikes_and_non_web_origins_are_not_sensitive() {
        for origin in [
            "https://not-gmail.com",
            "https://google.com",
            "https://xmail.google.com",
            "https://mail.google.com.evil.test",
            "https://notoutlook.live.com",
            "about:blank",
            "about:",
            "null",
            "",
            "file:///mail.google.com",
            "https://127.0.0.1",
            "https://[::1]",
        ] {
            assert_eq!(sensitive_host(origin), None, "{origin}");
        }
    }

    #[test]
    fn watch_mode_is_off_without_a_presence_source() {
        assert_eq!(evaluate(None, ["https://mail.google.com"]), WatchMode::Off);
    }

    #[test]
    fn watch_mode_pauses_only_past_the_bound_on_a_sensitive_origin() {
        let idle = WATCH_MODE_IDLE_BOUND;
        assert_eq!(
            evaluate(
                Some(idle - Duration::from_secs(1)),
                ["https://mail.google.com"]
            ),
            WatchMode::Active
        );
        assert_eq!(
            evaluate(Some(idle), ["https://example.com"]),
            WatchMode::Active
        );
        assert_eq!(
            evaluate(
                Some(idle),
                ["https://example.com", "https://mail.google.com"]
            ),
            WatchMode::Paused {
                watch_origin: "https://mail.google.com".to_owned(),
                host_idle: idle,
            }
        );
        // A live document URL reports only its origin.
        assert_eq!(
            evaluate(
                Some(idle),
                ["https://mail.google.com/mail/u/0/#inbox?q=secret"]
            ),
            WatchMode::Paused {
                watch_origin: "https://mail.google.com".to_owned(),
                host_idle: idle,
            }
        );
    }
}
