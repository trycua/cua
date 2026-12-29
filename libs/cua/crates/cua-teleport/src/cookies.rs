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
//! not `com`) is [`cua_home::site`], the one the Keyvault files and authorizes
//! items by: a list of its own here would file one owner's sign-in under a
//! name the Keyvault takes for another's.

/// Normalizes a cookie `host_key` or a host for comparison: trimmed,
/// lower-cased, without the dot of a domain cookie or the brackets of an IPv6
/// address ([`cua_home::site::host_of`]).
pub fn normalize_host(host: &str) -> String {
    cua_home::site::host_of(host)
}

/// Whether a cookie with this `host_key` belongs to the site whose
/// registrable-domain apex is `apex`. True for the apex itself, its leading-dot
/// domain form, and any subdomain under it; false for a look-alike or a
/// different registrable domain. An `apex` that is itself a public suffix
/// (`com.mx`) matches only itself: the names under it have different owners.
pub fn host_key_in_site(host_key: &str, apex: &str) -> bool {
    cua_home::site::host_in_site(&normalize_host(host_key), &normalize_host(apex))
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

/// The registrable domain of `host`, as the Keyvault groups it
/// ([`cua_home::site::site_of`]). A host that is itself a public suffix is
/// returned unchanged and has no siblings ([`host_key_in_site`], red-team F8).
pub fn registrable_domain(host: &str) -> String {
    cua_home::site::site_of(host)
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

    /// The hosts the Keyvault keeps apart are apart here too, and a site read
    /// from the browser is the one the Keyvault files it under.
    #[test]
    fn sites_are_the_ones_the_keyvault_uses() {
        for suffix in [
            "webflow.io",
            "supabase.co",
            "r2.dev",
            "hf.space",
            "duckdns.org",
            "s3.eu-west-1.amazonaws.com",
            "europe-west1.run.app",
            "uk.com",
            "art.br",
        ] {
            let (a, b) = (format!("alice.{suffix}"), format!("bob.{suffix}"));
            assert_eq!(registrable_domain(&format!("www.{a}")), a);
            assert_eq!(crate::passwords::site_for_host(&a), a);
            assert!(!host_key_in_site(&b, &registrable_domain(&a)), "{suffix}");
            assert!(!host_key_in_site(&a, suffix), "{suffix}");
        }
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
        // An address is its own site, brackets or not.
        assert_eq!(registrable_domain("127.0.0.1"), "127.0.0.1");
        assert!(host_key_in_site("[::1]", "::1"));
        // Two-label sites with a country domain are ordinary sites.
        assert_eq!(registrable_domain("api.t.co"), "t.co");
        assert_eq!(registrable_domain("api.id.me"), "id.me");
        assert_eq!(registrable_domain("www.example.de"), "example.de");
    }
}
