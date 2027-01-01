//! Where a spacesd lives and how its URL is shaped.
//!
//! Accepted forms:
//! - `http://host:port`, `https://host:port` (optionally with a path prefix),
//! - a bare `host:port` or `host` (plain HTTP, default port 3211),
//! - a relay machine URL `https://relay.example/m/<machine-id>`.

use crate::error::{Error, Result};
use cua_proto::SPACESD_DEFAULT_PORT;
use std::fmt;
use url::Url;

/// How the endpoint is reached. Decides the default transport.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EndpointKind {
    /// The spacesd listener itself (loopback, LAN, VM IP, container port).
    Direct,
    /// Through a `cua-relay` reverse tunnel (`/m/<machine-id>`).
    Relay {
        /// Machine id registered with the relay.
        machine_id: String,
    },
}

/// A parsed spacesd endpoint: an absolute base URL (scheme, authority and
/// an optional path prefix, never with a trailing slash) plus its kind.
#[derive(Clone, PartialEq, Eq)]
pub struct Endpoint {
    base: Url,
    kind: EndpointKind,
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Endpoint")
            .field("base", &self.base.as_str())
            .field("kind", &self.kind)
            .finish()
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.base.as_str())
    }
}

impl std::str::FromStr for Endpoint {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl Endpoint {
    /// Parses any of the accepted forms (see the module docs).
    pub fn parse(input: &str) -> Result<Self> {
        let input = input.trim();
        if input.is_empty() {
            return Err(Error::InvalidEndpoint("empty endpoint".into()));
        }
        let with_scheme = if input.contains("://") {
            input.to_string()
        } else {
            format!("http://{input}")
        };
        let mut url = Url::parse(&with_scheme)
            .map_err(|e| Error::InvalidEndpoint(format!("{}: {e}", shown(input))))?;
        let http = match url.scheme() {
            "http" | "https" => None,
            "grpc" | "h2c" => Some("http"),
            "grpcs" => Some("https"),
            other => {
                return Err(Error::InvalidEndpoint(format!(
                    "{}: unsupported scheme {other:?} (use http or https)",
                    shown(input)
                )));
            }
        };
        if let Some(http) = http {
            // Everything before the separator is the scheme, however it was
            // spelled (`GRPCS`): one left in place would connect without TLS.
            let rest = with_scheme.split_once("://").map_or("", |(_, rest)| rest);
            url = Url::parse(&format!("{http}://{rest}"))
                .map_err(|e| Error::InvalidEndpoint(format!("{}: {e}", shown(input))))?;
        }
        if url.host_str().is_none_or(str::is_empty) {
            return Err(Error::InvalidEndpoint(format!(
                "{}: missing host",
                shown(input)
            )));
        }
        // `h:80` parses as `http://h`, without a port: https, whose own port
        // is another, tells it from a bare `h`.
        if !input.contains("://")
            && url.port().is_none()
            && Url::parse(&format!("https://{input}")).is_ok_and(|u| u.port().is_none())
        {
            let _ = url.set_port(Some(SPACESD_DEFAULT_PORT));
        }
        // Credentials are never sent from the URL (they go in a header), and
        // the base is shown in errors and logs.
        let _ = url.set_username("");
        let _ = url.set_password(None);
        url.set_query(None);
        url.set_fragment(None);
        let trimmed = url.path().trim_end_matches('/').to_string();
        url.set_path(&trimmed);
        let kind = classify(&url);
        Ok(Self { base: url, kind })
    }

    /// Base URL (no trailing slash).
    pub fn base_url(&self) -> &Url {
        &self.base
    }

    /// Endpoint kind.
    pub fn kind(&self) -> &EndpointKind {
        &self.kind
    }

    /// Path prefix every request path is appended to ("" for a bare host).
    pub fn path_prefix(&self) -> &str {
        match self.base.path() {
            "/" => "",
            p => p,
        }
    }

    /// True for `https`.
    pub fn is_tls(&self) -> bool {
        self.base.scheme() == "https"
    }

    /// Host name or address.
    pub fn host(&self) -> &str {
        self.base.host_str().unwrap_or_default()
    }

    /// [`Self::host`] as TLS names it: an IPv6 address without its brackets.
    pub(crate) fn server_name(&self) -> &str {
        self.host().trim_matches(['[', ']'])
    }

    /// Port (explicit or scheme default).
    pub fn port(&self) -> u16 {
        self.base
            .port_or_known_default()
            .unwrap_or(SPACESD_DEFAULT_PORT)
    }

    /// `scheme://authority` without the path prefix.
    pub fn origin(&self) -> String {
        let mut origin = self.base.clone();
        origin.set_path("");
        origin.as_str().trim_end_matches('/').to_string()
    }

    /// Absolute HTTP URL of `path` (which may carry a query) under this
    /// endpoint's prefix. `path` may come from the guest and never leaves the
    /// prefix (another machine's, on a relay, with this client's
    /// credentials): its dot segments, plain or percent-encoded, its fragment
    /// and control characters are dropped.
    pub fn http_url(&self, path: &str) -> String {
        let path: String = path
            .split('#')
            .next()
            .unwrap_or_default()
            .chars()
            .filter(|c| !c.is_ascii_control())
            .collect();
        let (path, query) = match path.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (path.as_str(), None),
        };
        let mut url = format!("{}{}", self.origin(), self.path_prefix());
        // URL parsers read a backslash as a slash.
        let segments = path.strip_prefix(['/', '\\']).unwrap_or(path);
        let mut empty = true;
        for segment in segments.split(['/', '\\']).filter(|s| !climbs(s)) {
            url.push('/');
            url.push_str(segment);
            empty = false;
        }
        if empty {
            url.push('/');
        }
        if let Some(query) = query {
            url.push('?');
            url.push_str(query);
        }
        url
    }

    /// Absolute WebSocket URL (`ws`/`wss`) of `path` under this endpoint.
    pub fn ws_url(&self, path: &str) -> String {
        let http = self.http_url(path);
        if let Some(rest) = http.strip_prefix("https://") {
            format!("wss://{rest}")
        } else if let Some(rest) = http.strip_prefix("http://") {
            format!("ws://{rest}")
        } else {
            http
        }
    }
}

/// `input` for an error text, without what may be a secret in it: the query,
/// the fragment, and all of the address when it may name a user.
fn shown(input: &str) -> String {
    if input.contains('@') {
        return "<address with credentials>".into();
    }
    let end = input.find(['?', '#']).unwrap_or(input.len());
    input[..end].to_string()
}

/// Whether a path segment is, or once decoded contains, `.` or `..`.
fn climbs(segment: &str) -> bool {
    let decoded = segment
        .to_ascii_lowercase()
        .replace("%2e", ".")
        .replace("%2f", "/")
        .replace("%5c", "/");
    decoded.split('/').any(|part| matches!(part, "." | ".."))
}

fn classify(url: &Url) -> EndpointKind {
    let segments: Vec<&str> = url
        .path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();
    match segments.as_slice() {
        ["m", machine_id, ..] => EndpointKind::Relay {
            machine_id: (*machine_id).to_string(),
        },
        _ => EndpointKind::Direct,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_host_port_defaults_to_http() {
        let e = Endpoint::parse("10.0.0.5:4000").unwrap();
        assert_eq!(e.base_url().as_str(), "http://10.0.0.5:4000/");
        assert_eq!(e.kind(), &EndpointKind::Direct);
        assert_eq!(e.http_url("/health"), "http://10.0.0.5:4000/health");
    }

    #[test]
    fn bare_host_gets_default_port() {
        let e = Endpoint::parse("sandbox.local").unwrap();
        assert_eq!(e.port(), 3211);
        assert_eq!(e.origin(), "http://sandbox.local:3211");
    }

    #[test]
    fn a_bare_host_keeps_port_80() {
        for (input, origin) in [
            ("10.0.0.5:80", "http://10.0.0.5"),
            ("[::1]:80", "http://[::1]"),
            ("sandbox.local:80/m/abc", "http://sandbox.local"),
        ] {
            let e = Endpoint::parse(input).unwrap();
            assert_eq!(e.port(), 80, "{input}");
            assert_eq!(e.origin(), origin, "{input}");
        }
        assert_eq!(Endpoint::parse("10.0.0.5:443").unwrap().port(), 443);
        assert_eq!(Endpoint::parse("[::1]").unwrap().port(), 3211);
    }

    #[test]
    fn explicit_scheme_keeps_scheme_default_port() {
        let e = Endpoint::parse("https://env.example.com").unwrap();
        assert_eq!(e.port(), 443);
        assert!(e.is_tls());
        assert_eq!(
            e.ws_url("/media?ticket=a"),
            "wss://env.example.com/media?ticket=a"
        );
    }

    #[test]
    fn relay_url_is_classified() {
        let e = Endpoint::parse("https://relay.example/m/abc123").unwrap();
        assert_eq!(
            e.kind(),
            &EndpointKind::Relay {
                machine_id: "abc123".into()
            }
        );
        assert_eq!(e.ws_url("/media"), "wss://relay.example/m/abc123/media");
    }

    #[test]
    fn a_path_from_the_guest_stays_on_its_machine() {
        let e = Endpoint::parse("https://relay.example/m/mine").unwrap();
        for path in [
            "/../theirs/media?ticket=a",
            "../theirs/media?ticket=a",
            "/x/../../theirs/media",
            "/%2e%2E/theirs/media",
            "/.%2e/theirs/media",
            "/..%2ftheirs/media",
            "/%2e%2e%5ctheirs/media",
            "\\..\\theirs/media",
            "/.\t./theirs/media",
            "/..",
            "/..?x=1",
            "/media#/../../theirs",
        ] {
            for url in [e.http_url(path), e.ws_url(path)] {
                let parsed = Url::parse(&url).unwrap();
                assert!(parsed.path().starts_with("/m/mine/"), "{path}: {url}");
                assert!(!parsed.path().to_lowercase().contains("%2e"), "{url}");
                assert_eq!(parsed.host_str(), Some("relay.example"), "{url}");
            }
        }
        // Everything else arrives as it is.
        for path in [
            "/",
            "/media?ticket=a..b/../c",
            "/files/a%20b/..hidden/v1.2/",
            "/a//b",
            "/a%2Fb",
            "/?q=1",
        ] {
            assert_eq!(
                e.http_url(path),
                format!("https://relay.example/m/mine{path}")
            );
        }
        assert_eq!(e.http_url("media"), "https://relay.example/m/mine/media");
        assert_eq!(e.http_url(""), "https://relay.example/m/mine/");
    }

    #[test]
    fn rejects_garbage() {
        assert!(Endpoint::parse("").is_err());
        assert!(Endpoint::parse("ftp://x").is_err());
    }

    #[test]
    fn a_grpc_scheme_keeps_its_security_however_it_is_spelled() {
        for (input, url) in [
            (
                "grpcs://env.example.com:8443/p",
                "https://env.example.com:8443/p",
            ),
            (
                "GRPCS://env.example.com:8443/p",
                "https://env.example.com:8443/p",
            ),
            ("Grpcs://grpcs.example.com", "https://grpcs.example.com/"),
            ("gr\tpcs://env.example.com", "https://env.example.com/"),
            (
                "GRPC://grpc.example.com:50051",
                "http://grpc.example.com:50051/",
            ),
            (
                "H2C://h2c.example.com:50051",
                "http://h2c.example.com:50051/",
            ),
        ] {
            let e = Endpoint::parse(input).unwrap();
            assert_eq!(e.base_url().as_str(), url, "{input:?}");
            assert_eq!(e.is_tls(), url.starts_with("https"), "{input:?}");
        }
    }

    #[test]
    fn ipv6_bare() {
        let e = Endpoint::parse("[::1]:5000").unwrap();
        assert_eq!(e.origin(), "http://[::1]:5000");
    }

    #[test]
    fn credentials_in_a_url_are_never_kept_or_shown() {
        let e = Endpoint::parse("https://user:hunter2@env.example.com/p?token=hunter2").unwrap();
        assert_eq!(e.base_url().as_str(), "https://env.example.com/p");
        assert_eq!(e.http_url("/x"), "https://env.example.com/p/x");
        assert!(!format!("{e:?} {e} {}", e.origin()).contains("hunter2"));
        for input in [
            "ftp://user:hunter2@env.example.com",
            "ftp://env.example.com/?token=hunter2",
            "https://user:hunter2@env.example.com:99999",
            "https://user:hunt/er2@env example.com",
            "https://env example.com/?token=a@hunter2",
            "env.example.com:99999/#hunter2",
        ] {
            let e = Endpoint::parse(input).unwrap_err().to_string();
            assert!(!e.contains("hunt"), "{e}");
        }
        // What is no secret still says which address it was.
        let e = Endpoint::parse("ftp://env.example.com/a").unwrap_err();
        assert!(e.to_string().contains("ftp://env.example.com/a"), "{e}");
    }
}
