//! Which site a host belongs to: the grouping the Keyvault broker and the
//! app core both use, in one place so the two can never disagree.
//!
//! This is not a full Public Suffix List. It knows the common shapes of a
//! suffix many owners share (`com.mx`, `github.io`) and otherwise takes the
//! last two labels.

/// Second-level labels a country registry sells names under (`co.kr`,
/// `com.mx`, `gob.ar`).
const REGISTRY_LABELS: &[&str] = &[
    "ac", "co", "com", "edu", "go", "gob", "gouv", "gov", "gv", "mil", "ne", "net", "nom", "or",
    "org",
];

/// Registry suffixes whose second label is not one of [`REGISTRY_LABELS`].
const REGISTRY_DOMAINS: &[&str] = &[
    "asn.au", "id.au", "ltd.uk", "me.uk", "nhs.uk", "plc.uk", "sch.uk",
];

/// Domains whose owner hands subdomains to unrelated people.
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

/// Whether unrelated owners hold names directly under `domain` (a lower-case
/// host): a top-level domain, a registry's second level or a shared host.
pub fn is_public_suffix(domain: &str) -> bool {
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

/// The host of a cookie domain, an origin or a host: scheme, credentials,
/// port and path are dropped, leading and trailing dots too, and it is
/// lower-cased (`https://App.GitHub.com:8443/x` and `.app.github.com` are
/// `app.github.com`; `http://[::1]:80` is `::1`). A backslash ends the host,
/// as it does in a browser.
pub fn host_of(domain: &str) -> String {
    let d = domain.trim();
    let d = match d.split_once("://") {
        Some((scheme, rest))
            if scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')) =>
        {
            rest
        }
        _ => d,
    };
    let d = d.split(['/', '\\', '?', '#']).next().unwrap_or(d);
    let d = d.rsplit_once('@').map_or(d, |(_, r)| r);
    if let Some((v6, _)) = d.strip_prefix('[').and_then(|r| r.split_once(']')) {
        return v6.to_ascii_lowercase();
    }
    let d = match d.rsplit_once(':') {
        Some((h, port)) if port.bytes().all(|c| c.is_ascii_digit()) && !h.contains(':') => h,
        _ => d,
    };
    d.trim_matches('.').to_ascii_lowercase()
}

/// A conservative registrable domain for a cookie host, an origin or a host:
/// the shortest parent of [`host_of`] that is not a shared suffix
/// (`www.shop.com.mx` is `shop.com.mx`, `alice.github.io` is itself). A bare
/// suffix and an IP address are their own site.
pub fn site_of(domain: &str) -> String {
    let host = host_of(domain);
    if host.contains(':') || host.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return host;
    }
    let mut site = host.as_str();
    while !is_public_suffix(site)
        && let Some((_, parent)) = site.split_once('.')
        && !is_public_suffix(parent)
    {
        site = parent;
    }
    site.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrelated_owners_under_a_shared_suffix_are_separate_sites() {
        for (host, site) in [
            (".github.com", "github.com"),
            ("https://gist.github.com:8443/x", "github.com"),
            ("www.bbc.co.uk", "bbc.co.uk"),
            ("www.bank.com.mx", "bank.com.mx"),
            ("shop.com.sg", "shop.com.sg"),
            ("a.b.example.co.kr", "example.co.kr"),
            ("dept.gob.ar", "dept.gob.ar"),
            ("x.alice.github.io", "alice.github.io"),
            ("app-1.vercel.app", "app-1.vercel.app"),
            ("svc-uc.a.run.app", "svc-uc.a.run.app"),
            ("api.t.co", "t.co"),
            ("api.id.me", "id.me"),
            ("www.example.de", "example.de"),
            // A bare suffix is itself, never its parent.
            ("com.mx", "com.mx"),
            ("github.io", "github.io"),
            ("a.run.app", "a.run.app"),
            ("localhost", "localhost"),
            ("http://127.0.0.1:8000", "127.0.0.1"),
            ("http://[::1]:8000", "::1"),
            ("api.github.com.", "github.com"),
            ("", ""),
        ] {
            assert_eq!(site_of(host), site, "{host}");
        }
    }

    #[test]
    fn the_host_is_the_one_a_browser_would_open() {
        for (url, host) in [
            (r"https://evil.example\@github.com/", "evil.example"),
            ("https://user:pw@github.com/", "github.com"),
            ("evil.example/?next=https://github.com", "evil.example"),
            ("https://[2001:DB8::1]:8443/x", "2001:db8::1"),
            ("GitHub.com.:443", "github.com"),
        ] {
            assert_eq!(host_of(url), host, "{url}");
        }
    }
}
