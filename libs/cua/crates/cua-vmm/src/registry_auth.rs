//! Which registry a credential may be sent to: the one rule every pull
//! follows (the container engine here, cua-image's registry client, the
//! built-in runtime's downloads).
//!
//! `CUA_REGISTRY_USERNAME` and `CUA_REGISTRY_PASSWORD` belong to one host:
//! `CUA_REGISTRY_HOST`, else [`DEFAULT_REGISTRY_HOST`]. An image reference
//! can name any host, so a credential goes out only when the host matches.

use crate::types::RegistryCredentials;

/// The user of the environment's registry credentials.
pub const USERNAME_ENV: &str = "CUA_REGISTRY_USERNAME";
/// Their password (or token).
pub const PASSWORD_ENV: &str = "CUA_REGISTRY_PASSWORD";
/// The one registry host they are for ([`DEFAULT_REGISTRY_HOST`] when unset
/// or empty).
pub const HOST_ENV: &str = "CUA_REGISTRY_HOST";

/// The registry Cua publishes its images to.
pub const DEFAULT_REGISTRY_HOST: &str = "ghcr.io";

/// One spelling per registry host: lowercase, without the default HTTPS
/// port, Docker Hub's hosts as `docker.io`. Any other port stays: it is
/// another registry.
pub fn normalize_registry(host: &str) -> String {
    let host = host.trim().to_ascii_lowercase();
    let host = strip_default_https_port(&host);
    match host {
        "index.docker.io" | "registry-1.docker.io" => "docker.io".into(),
        other => other.into(),
    }
}

/// Strips `:443` only when it is unambiguously a port (bracketed `[...]:443`
/// or single-colon `host:443`), leaving unbracketed IPv6 literals intact.
fn strip_default_https_port(host: &str) -> &str {
    let Some(base) = host.strip_suffix(":443") else {
        return host;
    };
    let bracketed = base.len() > 2
        && base.starts_with('[')
        && base.ends_with(']')
        && !base[1..base.len() - 1].contains(['[', ']']);
    let single_colon = !base.is_empty() && !base.contains([':', '[', ']']);
    if bracketed || single_colon {
        base
    } else {
        host
    }
}

/// Whether the first `/` segment of a reference names an explicit (or
/// malformed) registry host rather than a repository namespace.
pub(crate) fn has_registry_prefix(first: &str) -> bool {
    // Docker reads an uppercase first component as a host too:
    // repository names are lowercase.
    first.is_empty()
        || first.contains(['.', ':', '@'])
        || first == "localhost"
        || first.contains(|c: char| c.is_ascii_uppercase() || c.is_whitespace())
}

/// The normalized registry host of an image reference, docker-CLI style
/// (`python` and `library/python` are `docker.io`).
///
/// Splits on the first `/` before considering digests (`@sha256:...` belongs
/// after `/`), so userinfo before `/` is never stripped into a default-host
/// lookup. Malformed first segments containing `@` or internal whitespace fail
/// closed instead of falling back to `docker.io`.
pub fn registry_of(reference: &str) -> String {
    let reference = reference.trim();
    if reference.is_empty() {
        return String::new();
    }
    match reference.split_once('/') {
        Some((first, _)) if first.is_empty() || first.contains(char::is_whitespace) => {
            String::new()
        }
        Some((first, _)) if has_registry_prefix(first) => normalize_registry(first),
        _ => "docker.io".into(),
    }
}

/// The environment's credentials when they are for `registry`, bound to it.
pub fn env_credentials(registry: &str) -> Option<RegistryCredentials> {
    env_credentials_from(registry, |k| std::env::var(k).ok())
}

/// [`env_credentials`], reading variables through `var`.
pub(crate) fn env_credentials_from(
    registry: &str,
    var: impl Fn(&str) -> Option<String>,
) -> Option<RegistryCredentials> {
    let set = |k| var(k).filter(|v| !v.trim().is_empty());
    let (username, password) = (set(USERNAME_ENV)?, set(PASSWORD_ENV)?);
    let host = set(HOST_ENV).unwrap_or_else(|| DEFAULT_REGISTRY_HOST.into());
    let creds =
        RegistryCredentials::new(username, password).for_registry(normalize_registry(&host));
    if creds.applies_to(registry) {
        return Some(creds);
    }
    tracing::debug!(
        registry,
        bound_to = ?creds.registry,
        "the environment's registry credentials are for another host; not sent"
    );
    None
}

/// Credentials for pulling `reference`: `explicit` when they are for its
/// registry, else the environment's when those are. None at all for
/// [`RegistryCredentials::anonymous`].
#[cfg(feature = "container")]
pub(crate) fn pull_credentials(
    reference: &str,
    explicit: Option<&RegistryCredentials>,
    var: impl Fn(&str) -> Option<String>,
) -> Option<RegistryCredentials> {
    if explicit.is_some_and(RegistryCredentials::is_anonymous) {
        return None;
    }
    let registry = registry_of(reference);
    explicit
        .map(|c| c.bound_to(reference))
        .filter(|c| c.applies_to(&registry))
        .or_else(|| env_credentials_from(&registry, var))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(host: Option<&'static str>) -> impl Fn(&str) -> Option<String> {
        move |k| match k {
            USERNAME_ENV => Some("bot".into()),
            PASSWORD_ENV => Some("s3cret".into()),
            HOST_ENV => host.map(str::to_string),
            _ => None,
        }
    }

    fn sent_to(host: Option<&'static str>, registry: &str) -> bool {
        env_credentials_from(registry, env(host)).is_some()
    }

    #[test]
    fn hosts_have_one_spelling() {
        assert_eq!(normalize_registry(" GHCR.io "), "ghcr.io");
        assert_eq!(normalize_registry("ghcr.io:443"), "ghcr.io");
        assert_eq!(normalize_registry("ghcr.io:8443"), "ghcr.io:8443");
        assert_eq!(normalize_registry("[2001:db8::1]:443"), "[2001:db8::1]");
        assert_eq!(
            normalize_registry("[2001:db8::1]:8443"),
            "[2001:db8::1]:8443"
        );
        assert_eq!(normalize_registry("2001:db8::443"), "2001:db8::443");
        assert_eq!(normalize_registry("[::1]:443"), "[::1]");
        assert_eq!(normalize_registry("::443"), "::443");
        assert_eq!(normalize_registry(":443"), ":443");
        assert_eq!(normalize_registry("[]:443"), "[]:443");
        for hub in ["docker.io", "Index.Docker.io", "registry-1.docker.io:443"] {
            assert_eq!(normalize_registry(hub), "docker.io");
        }
    }

    #[test]
    fn references_name_their_registry() {
        for (reference, host) in [
            ("python", "docker.io"),
            ("python@sha256:00", "docker.io"),
            ("library/python", "docker.io"),
            ("localhost/app", "localhost"),
            (" localhost/app", "localhost"),
            ("LOCALHOST/app", "localhost"),
            ("GHCR.io/org/app", "ghcr.io"),
            ("evil.example/img", "evil.example"),
            ("evil.example:5000/ghcr.io/app", "evil.example:5000"),
            ("evil.example/app@sha256:00", "evil.example"),
            ("[2001:db8::1]:443/org/app", "[2001:db8::1]"),
            ("2001:db8::443/org/app", "2001:db8::443"),
            ("ghcr.io@evil.example/org/app", "ghcr.io@evil.example"),
            ("evil.example@ghcr.io/org/app", "evil.example@ghcr.io"),
            ("user@localhost/app", "user@localhost"),
            ("foo bar/app", ""),
            ("ghcr.io /app", ""),
            ("/app", ""),
            ("", ""),
        ] {
            assert_eq!(registry_of(reference), host, "{reference}");
        }
        // Malformed references never match valid registry credentials.
        for malformed in [
            "ghcr.io@evil.example/org/app",
            "evil.example@ghcr.io/org/app",
            "foo bar/app",
            "ghcr.io /app",
            "/app",
            "",
        ] {
            let parsed = registry_of(malformed);
            for target in ["docker.io", "ghcr.io", "evil.example"] {
                assert!(!sent_to(Some(target), &parsed), "{malformed} vs {target}");
            }
            let bound = RegistryCredentials::new("u", "p").bound_to(malformed);
            assert!(!bound.applies_to(&parsed), "{malformed}");
        }
    }

    #[test]
    fn without_a_host_env_credentials_are_for_the_cua_registry_only() {
        for host in [None, Some(""), Some("  ")] {
            assert!(sent_to(host, "ghcr.io"));
            for other in [
                "evil.example",
                "docker.io",
                "index.docker.io",
                "localhost:5000",
            ] {
                assert!(!sent_to(host, other), "{host:?} {other}");
            }
        }
    }

    #[test]
    fn a_host_must_match_exactly() {
        for ok in ["ghcr.io", "GHCR.IO", "ghcr.io:443"] {
            assert!(sent_to(Some("Ghcr.io"), ok), "{ok}");
        }
        for bad in [
            "ghcr.io.evil.example",
            "evil-ghcr.io",
            "evil.ghcr.io",
            "ghcr.io:8443",
            "ghcr.io@evil.example",
            "ghcr.io.",
            "",
        ] {
            assert!(!sent_to(Some("ghcr.io"), bad), "{bad}");
        }
        assert!(sent_to(Some("docker.io"), "index.docker.io"));
        assert!(sent_to(Some("localhost:5000"), "localhost:5000"));
        assert!(!sent_to(Some("localhost:5000"), "localhost:5001"));
        // The default does not add to a configured host.
        assert!(!sent_to(Some("registry.example.com"), "ghcr.io"));
        // A URL is no host: it matches nothing.
        assert!(!sent_to(Some("https://ghcr.io"), "ghcr.io"));
    }

    #[test]
    fn half_a_credential_is_none() {
        let only_user = |k: &str| (k == USERNAME_ENV).then(|| "bot".to_string());
        assert_eq!(env_credentials_from("ghcr.io", only_user), None);
        let empty = |k: &str| (k != HOST_ENV).then(String::new);
        assert_eq!(env_credentials_from("ghcr.io", empty), None);
    }

    #[test]
    fn unbound_credentials_apply_nowhere_until_bound() {
        let c = RegistryCredentials::new("u", "p");
        assert!(!c.applies_to("ghcr.io"));
        let c = c.bound_to("ghcr.io/org/app");
        assert!(c.applies_to("ghcr.io") && !c.applies_to("evil.example"));
        // Binding again never moves them.
        assert!(!c.bound_to("evil.example/img").applies_to("evil.example"));
    }

    #[cfg(feature = "container")]
    #[test]
    fn engine_pulls_send_credentials_to_their_registry_only() {
        let user = |r: &str, c: Option<&RegistryCredentials>, host| {
            pull_credentials(r, c, env(host)).map(|c| c.username)
        };
        let evil = format!("evil.example/{}:{}", "img", "tag");
        let lookalike = format!("ghcr.io.{evil}");
        let ours = "ghcr.io/org/app";
        for host in [None, Some(""), Some("ghcr.io")] {
            assert_eq!(user(&evil, None, host), None);
            assert_eq!(user(&lookalike, None, host), None);
            assert_eq!(user("python", None, host), None);
            assert_eq!(user(ours, None, host).as_deref(), Some("bot"));
        }
        let mine = RegistryCredentials::new("me", "p").for_registry("GHCR.io");
        assert_eq!(user(ours, Some(&mine), None).as_deref(), Some("me"));
        assert_eq!(user(&evil, Some(&mine), None), None);
        // Explicit ones for another registry leave the environment's in place.
        let quay = RegistryCredentials::new("q", "p").for_registry("quay.io");
        assert_eq!(user(ours, Some(&quay), None).as_deref(), Some("bot"));
        // An anonymous pull never gets the environment's.
        let nobody = RegistryCredentials::anonymous();
        assert_eq!(user(ours, Some(&nobody), None), None);
        assert_eq!(user(ours, Some(&nobody.bound_to(ours)), None), None);
    }

    #[test]
    fn anonymous_stays_anonymous_wherever_it_is_bound() {
        use crate::types::{ImageSource, StartSpec};
        let nobody = RegistryCredentials::anonymous();
        for c in [
            nobody.clone(),
            nobody.bound_to("ghcr.io/org/app"),
            nobody.clone().for_registry("ghcr.io"),
        ] {
            assert!(c.is_anonymous());
            assert!(c.applies_to("ghcr.io") && c.applies_to("evil.example"));
        }
        // Kept for the sidecars too, whatever the main image is.
        for image in [ImageSource::oci("ghcr.io/org/app"), ImageSource::Existing] {
            let spec = StartSpec::new("s", image).registry_auth(nobody.clone());
            assert!(spec.bound_registry_auth().unwrap().is_anonymous());
        }
    }

    #[test]
    fn a_spec_binds_its_credentials_to_the_main_image() {
        use crate::types::{ImageSource, StartSpec};
        let spec =
            |image| StartSpec::new("s", image).registry_auth(RegistryCredentials::new("u", "p"));
        let c = spec(ImageSource::oci("ghcr.io/org/app"))
            .bound_registry_auth()
            .unwrap();
        assert!(c.applies_to("ghcr.io"));
        assert!(!c.applies_to(&registry_of("evil.example/sidecar")));
        // Nothing to bind to: a sidecar's registry must not get them.
        assert_eq!(spec(ImageSource::Existing).bound_registry_auth(), None);
    }
}
