// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Per-site cookie selection: which cookie rows belong to the site the user
//! chose (red-team F8).
//!
//! When a user teleports one site, capture filters the copied cookie store to
//! that site's rows (`DELETE ... WHERE host_key NOT IN (...)`). Getting the set
//! wrong breaks in both directions:
//!
//! - too narrow (only the exact apex) deletes the `.apex` domain cookies and
//!   the `api.apex` / `gist.apex` host cookies, so the teleported session is
//!   broken and users escalate to "whole browser", a far worse leak;
//! - too broad (any suffix match) pulls cookies for sibling tenants or
//!   subdomains the user did not mean to include.
//!
//! The correct set for a chosen registrable-domain apex is exactly
//! `{ apex, .apex, and every host key ending in .apex }`. This module computes
//! that membership, normalizing the leading dot of domain cookies and folding
//! case, and never matches a look-alike apex (`evilgithub.com`,
//! `github.com.evil.example`).
//!
//! Registrable-domain grouping itself (deciding that `github.com` is the apex,
//! not `com`) depends on a current Public Suffix List; [`registrable_domain`]
//! is a conservative stand-in that leans toward under-capture. It knows the
//! common suffixes under which unrelated owners register names (`com.mx`,
//! `github.io`), and a bare suffix is never a site with subdomains.

/// Normalizes a cookie `host_key` or a host for comparison: trims surrounding
/// whitespace, strips a single leading dot (the domain-cookie marker) and
/// lower-cases it.
pub fn normalize_host(host: &str) -> String {
    host.trim()
        .strip_prefix('.')
        .unwrap_or_else(|| host.trim())
        .to_ascii_lowercase()
}

/// Whether a cookie with this `host_key` belongs to the site whose
/// registrable-domain apex is `apex`. True for the apex itself, its leading-dot
/// domain form, and any subdomain under it; false for a look-alike or a
/// different registrable domain. An `apex` that is itself a public suffix
/// (`com.mx`) matches only itself: the names under it have different owners.
pub fn host_key_in_site(host_key: &str, apex: &str) -> bool {
    let h = normalize_host(host_key);
    let a = normalize_host(apex);
    if a.is_empty() || h.is_empty() {
        return false;
    }
    h == a || (!is_public_suffix(&a) && h.ends_with(&format!(".{a}")))
}

/// Splits `host_keys` into the rows kept for `apex` and the rows dropped. The
/// dropped rows are what capture deletes so they never enter the vault.
pub fn partition_host_keys<'a>(
    host_keys: impl IntoIterator<Item = &'a str>,
    apex: &str,
) -> (Vec<&'a str>, Vec<&'a str>) {
    let mut kept = Vec::new();
    let mut dropped = Vec::new();
    for h in host_keys {
        if host_key_in_site(h, apex) {
            kept.push(h);
        } else {
            dropped.push(h);
        }
    }
    (kept, dropped)
}

/// Second-level labels that country registries sell names under
/// (`example.co.uk`, `example.com.mx`).
const REGISTRY_LABELS: &[&str] = &[
    "ac", "co", "com", "edu", "go", "gob", "gouv", "gov", "gv", "mil", "ne", "net", "nom", "or",
    "org",
];

/// Registry domains whose label is an ordinary name elsewhere (`id.me`).
const REGISTRY_DOMAINS: &[&str] = &[
    "asn.au", "id.au", "ltd.uk", "me.uk", "nhs.uk", "plc.uk", "sch.uk",
];

/// Hosting domains whose direct subdomains belong to different customers.
const SHARED_HOSTS: &[&str] = &[
    "a.run.app",
    "appspot.com",
    "azurestaticapps.net",
    "azurewebsites.net",
    "blogspot.com",
    "cloudfront.net",
    "firebaseapp.com",
    "fly.dev",
    "github.io",
    "gitlab.io",
    "glitch.me",
    "herokuapp.com",
    "myshopify.com",
    "netlify.app",
    "ngrok-free.app",
    "ngrok.app",
    "ngrok.io",
    "onrender.com",
    "pages.dev",
    "s3.amazonaws.com",
    "streamlit.app",
    "surge.sh",
    "trycloudflare.com",
    "vercel.app",
    "web.app",
    "workers.dev",
];

/// Whether unrelated owners hold the names directly under `domain`
/// (normalized): a top-level domain, a country's registry domain, or a shared
/// hosting domain.
fn is_public_suffix(domain: &str) -> bool {
    match domain.split_once('.') {
        None => true,
        Some((second, tld)) => {
            SHARED_HOSTS.contains(&domain)
                || REGISTRY_DOMAINS.contains(&domain)
                || (tld.len() == 2
                    && tld.bytes().all(|b| b.is_ascii_alphabetic())
                    && REGISTRY_LABELS.contains(&second))
        }
    }
}

/// The registrable domain of `host`: its longest known public suffix plus one
/// label. A suffix this does not know splits after the last label, so it
/// groups names an exact Public Suffix List may keep apart; a host that is
/// itself a public suffix is returned unchanged and has no siblings
/// ([`host_key_in_site`], red-team F8).
pub fn registrable_domain(host: &str) -> String {
    let host = normalize_host(host);
    let labels: Vec<&str> = host.split('.').filter(|l| !l.is_empty()).collect();
    let mut site = labels.join(".");
    // From the longest candidate down, so `a.run.app` wins over `app`.
    for i in 1..labels.len() {
        let suffix = labels[i..].join(".");
        if is_public_suffix(&site) || is_public_suffix(&suffix) {
            break;
        }
        site = suffix;
    }
    site
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fixture cookie row (name + host_key), as a browser Cookies DB stores.
    struct Cookie {
        /// The cookie name (documents the `__Host-`/`__Secure-` cases).
        #[allow(dead_code)]
        name: &'static str,
        host_key: &'static str,
    }

    fn fixtures() -> Vec<Cookie> {
        vec![
            // github.com apex and its subdomains / domain cookies.
            Cookie {
                name: "__Host-user_session",
                host_key: "github.com",
            },
            Cookie {
                name: "__Secure-logged_in",
                host_key: ".github.com",
            },
            Cookie {
                name: "_gh_sess",
                host_key: "api.github.com",
            },
            Cookie {
                name: "gist_session",
                host_key: "gist.github.com",
            },
            Cookie {
                name: "deep",
                host_key: "raw.githubusercontent.example",
            }, // different apex
            // Look-alikes and unrelated sites that must NOT be captured.
            Cookie {
                name: "evil",
                host_key: "evilgithub.com",
            },
            Cookie {
                name: "suffix_spoof",
                host_key: "github.com.evil.example",
            },
            Cookie {
                name: "gitlab",
                host_key: ".gitlab.com",
            },
            Cookie {
                name: "bank",
                host_key: "login.bank.example",
            },
        ]
    }

    #[test]
    fn keeps_the_site_and_its_subdomains_only() {
        let apex = "github.com";
        let (kept, dropped) = partition_host_keys(fixtures().iter().map(|c| c.host_key), apex);
        assert_eq!(
            kept,
            vec![
                "github.com",
                ".github.com",
                "api.github.com",
                "gist.github.com"
            ]
        );
        // Every look-alike and sibling is dropped.
        assert!(dropped.contains(&"evilgithub.com"));
        assert!(dropped.contains(&"github.com.evil.example"));
        assert!(dropped.contains(&".gitlab.com"));
        assert!(dropped.contains(&"login.bank.example"));
        assert!(dropped.contains(&"raw.githubusercontent.example"));
    }

    #[test]
    fn host_and_secure_prefixed_cookies_are_matched_by_host_key() {
        // `__Host-` cookies are host-only (no leading dot); `__Secure-` may be
        // domain cookies (leading dot). Both resolve to the same site.
        assert!(host_key_in_site("github.com", "github.com"));
        assert!(host_key_in_site(".github.com", "github.com"));
        // The chosen apex may itself be given with a leading dot or odd case.
        assert!(host_key_in_site("API.GitHub.com", ".GitHub.Com"));
    }

    #[test]
    fn does_not_over_or_under_match() {
        // Under-match guard: the apex, dotted form and subdomains all match.
        for h in [
            "github.com",
            ".github.com",
            "sub.github.com",
            "a.b.github.com",
        ] {
            assert!(host_key_in_site(h, "github.com"), "{h} should match");
        }
        // Over-match guard: prefixes, suffixes and siblings do not.
        for h in [
            "notgithub.com",
            "github.com.evil.example",
            "github.co",
            "gitlab.com",
            "",
        ] {
            assert!(!host_key_in_site(h, "github.com"), "{h} must not match");
        }
    }

    #[test]
    fn registrable_domain_groups_common_cases_and_fails_safe() {
        assert_eq!(registrable_domain("api.github.com"), "github.com");
        assert_eq!(registrable_domain("github.com"), "github.com");
        assert_eq!(registrable_domain("www.example.co.uk"), "example.co.uk");
        assert_eq!(registrable_domain("shop.example.co.uk"), "example.co.uk");
        // A single-label host is its own isolated origin.
        assert_eq!(registrable_domain("localhost"), "localhost");
        // A host under an unknown suffix groups by its last two labels.
        assert_eq!(registrable_domain("a.b.internal"), "b.internal");
    }

    /// Choosing one bank, shop or hosted app must never take a neighbour's
    /// sign-in with it.
    #[test]
    fn unrelated_owners_under_one_suffix_stay_apart() {
        for (host, site, suffix) in [
            ("www.bank.com.mx", "bank.com.mx", "com.mx"),
            ("login.shop.com.sg", "shop.com.sg", "com.sg"),
            ("a.example.co.kr", "example.co.kr", "co.kr"),
            ("x.dept.gob.ar", "dept.gob.ar", "gob.ar"),
            ("alice.github.io", "alice.github.io", "github.io"),
            ("api.app-1.vercel.app", "app-1.vercel.app", "vercel.app"),
            ("svc-uc.a.run.app", "svc-uc.a.run.app", "a.run.app"),
        ] {
            assert_eq!(registrable_domain(host), site);
            assert!(host_key_in_site(host, site), "{host} in {site}");
            // The suffix itself is a site of its own, without subdomains.
            assert_eq!(registrable_domain(suffix), suffix);
            assert!(host_key_in_site(suffix, suffix));
            assert!(!host_key_in_site(host, suffix), "{host} in {suffix}");
        }
        assert!(!host_key_in_site("github.com", "com"));
        // Two-label sites with a country domain are ordinary sites.
        assert_eq!(registrable_domain("api.t.co"), "t.co");
        assert_eq!(registrable_domain("api.id.me"), "id.me");
        assert_eq!(registrable_domain("www.example.de"), "example.de");
    }
}
