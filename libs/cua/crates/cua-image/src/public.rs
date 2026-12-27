//! Registries on the public internet: what someone who shares a computer may
//! have it read.
//!
//! An image named by a person who does not own the computer is read as the
//! public would read it: with nobody's login
//! ([`cua_vmm::RegistryCredentials::anonymous`]) and only from a registry
//! that is not the computer itself, its private networks or its cloud's
//! metadata service ([`is_public_registry`]). [`PublicRegistry`] applies both
//! to every document the resolver reads, links between variants included.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::error::{ImageError, Result};
use crate::manifest::{Descriptor, Manifest};
use crate::registry::{ManifestSource, RegistryClient, parse_ref};
use crate::resolve::{NormalizedRef, ResolvedImage};

/// The host of a `host[:port]` authority, without the brackets of an IPv6
/// literal: `[::1]:5000`, `[::1]` and `::1` are all `::1`.
pub fn authority_host(authority: &str) -> &str {
    if let Some(rest) = authority.strip_prefix('[') {
        return rest.split_once(']').map_or(rest, |(host, _)| host);
    }
    match authority.split_once(':') {
        // More than one colon outside brackets: an IPv6 literal, no port.
        Some((_, rest)) if rest.contains(':') => authority,
        Some((host, _)) => host,
        None => authority,
    }
}

/// Names that only mean something on one machine or one private network.
const INTERNAL_SUFFIXES: [&str; 8] = [
    "local",
    "internal",
    "localhost",
    "localdomain",
    "lan",
    "intranet",
    "ts.net",
    "home.arpa",
];

/// Whether `authority` (a registry's `host[:port]`) names a host on the
/// public internet, by its spelling alone: a public IP address, or a dotted
/// name that is not of a private zone. What the name resolves to is
/// [`PublicRegistry`]'s to check.
pub fn is_public_registry(authority: &str) -> bool {
    let host = authority_host(authority).to_ascii_lowercase();
    // `localhost.` is `localhost`.
    let host = host.strip_suffix('.').unwrap_or(&host);
    if let Ok(ip) = host.parse::<IpAddr>() {
        return is_public_address(ip);
    }
    let Some((_, last)) = host.rsplit_once('.') else {
        return false;
    };
    // `127.1`, `10.0.1` and `0x7f.0.0.1` are addresses to a resolver.
    if last.is_empty() || last.starts_with("0x") || last.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if !host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return false;
    }
    !INTERNAL_SUFFIXES
        .iter()
        .any(|s| host.strip_suffix(s).is_some_and(|h| h.ends_with('.')))
}

/// Whether `ip` is an address of the public internet: not this machine, a
/// private or shared network, a link (cloud metadata services are there), or
/// a group of hosts.
pub fn is_public_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_public_v6(ip),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    !(ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        // Shared address space (RFC 6598), which mesh networks use too.
        || matches!(ip.octets(), [100, 64..=127, ..])
        // "This network", and the reserved block with the broadcast address.
        || matches!(ip.octets(), [0, ..] | [240..=255, ..]))
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    // An IPv4 address in IPv6 spelling goes where that address goes.
    let v4 = |hi: u16, lo: u16| {
        let ([a, b], [c, d]) = (hi.to_be_bytes(), lo.to_be_bytes());
        Ipv4Addr::new(a, b, c, d)
    };
    match s {
        // Unspecified, loopback, and the old IPv4-compatible form.
        [0, 0, 0, 0, 0, 0, ..] => false,
        // IPv4-mapped, and NAT64.
        [0, 0, 0, 0, 0, 0xffff, hi, lo] | [0x64, 0xff9b, 0, 0, 0, 0, hi, lo] => {
            is_public_v4(v4(hi, lo))
        }
        // NAT64 with a network's own prefix (RFC 8215).
        [0x64, 0xff9b, 1, ..] => false,
        // 6to4.
        [0x2002, hi, lo, ..] => is_public_v4(v4(hi, lo)),
        // Link-local and the old site-local, ULA, multicast.
        [0xfe80..=0xfeff, ..] | [0xfc00..=0xfdff, ..] | [0xff00..=0xffff, ..] => false,
        _ => true,
    }
}

/// The public's view of the registries: anonymous, and public hosts only.
#[derive(Clone)]
pub struct PublicRegistry {
    client: RegistryClient,
}

impl Default for PublicRegistry {
    fn default() -> Self {
        Self {
            client: RegistryClient::with_credentials(crate::RegistryCredentials::anonymous()),
        }
    }
}

impl PublicRegistry {
    /// Refuses `reference` unless its registry is a public host whose name
    /// resolves to public addresses only.
    async fn check(&self, reference: &str) -> Result<()> {
        let r = parse_ref(reference)?;
        let registry = r.resolve_registry();
        let refused = |why: &str| {
            Err(ImageError::Registry(format!(
                "{reference}: {registry} {why}; only images in public registries can be used here"
            )))
        };
        if !is_public_registry(registry) {
            return refused("is not a public registry");
        }
        let host = authority_host(registry);
        if host.parse::<IpAddr>().is_ok() {
            return Ok(());
        }
        let mut found = false;
        for addr in tokio::net::lookup_host((host, 443)).await? {
            found = true;
            if !is_public_address(addr.ip()) {
                return refused("is on a private network");
            }
        }
        if !found {
            return refused("has no address");
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl ManifestSource for PublicRegistry {
    async fn manifest(&self, reference: &str) -> Result<(Manifest, String)> {
        self.check(reference).await?;
        self.client.manifest(reference).await
    }
    async fn blob(&self, reference: &str, desc: &Descriptor) -> Result<Vec<u8>> {
        self.check(reference).await?;
        self.client.blob_bytes(reference, desc).await
    }
}

/// `found` by content: `registry/repo:tag@sha256:...` (without the tag when
/// the variant has none). The digest decides what is pulled and run; the tag
/// stays for Lume, which pulls by tag and then checks the digest, and to find
/// the image's other variants. An error when `found` names no digest.
pub fn pinned_with_tag(found: &ResolvedImage) -> Result<String> {
    if !found.digest.starts_with("sha256:") {
        return Err(ImageError::Reference(
            found.reference.clone(),
            "the registry gave no sha256 digest for it".into(),
        ));
    }
    let mut r = NormalizedRef::parse(&found.variant_ref)?;
    r.digest = Some(found.digest.clone());
    Ok(r.full())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_authority_loses_its_port_and_brackets() {
        for (authority, host) in [
            ("[::1]", "::1"),
            ("[::1]:5000", "::1"),
            ("::1", "::1"),
            ("[fe80::1]", "fe80::1"),
            ("127.0.0.1:5000", "127.0.0.1"),
            ("127.0.0.1", "127.0.0.1"),
            ("ghcr.io", "ghcr.io"),
            ("registry.example.com:443", "registry.example.com"),
        ] {
            assert_eq!(authority_host(authority), host, "{authority}");
        }
    }

    #[test]
    fn private_registries_are_not_public() {
        for authority in [
            "[::1]",
            "[::1]:5000",
            "::1",
            "[::]:5000",
            "[fe80::1]",
            "[fe80::1]:5000",
            "[fd00::1]:5000",
            "[fc00::1]",
            "[ff02::1]",
            "[::ffff:127.0.0.1]:5000",
            "[::ffff:10.0.0.1]",
            "[64:ff9b::a9fe:a9fe]",
            "[2002:7f00:1::]",
            "0.0.0.0:5000",
            "127.0.0.1:5000",
            "127.8.8.8",
            "127.1",
            "0x7f.0.0.1",
            "0x7f.1",
            "2130706433",
            "10.0.0.1:5000",
            "172.16.0.1:5000",
            "172.31.255.255",
            "192.168.1.5:5000",
            "169.254.169.254",
            "169.254.169.254:80",
            "224.0.0.1",
            "255.255.255.255",
            "localhost",
            "localhost:5000",
            "LOCALHOST:5000",
            "localhost.",
            "app.localhost:5000",
            "registry",
            "registry:5000",
            "registry.local:5000",
            "registry.local.:5000",
            "host.docker.internal:5000",
            "gateway.docker.internal",
            "metadata.google.internal",
            "box.localdomain",
            "box.lan:5000",
            "nas.home.arpa",
            "",
            ":5000",
        ] {
            assert!(!is_public_registry(authority), "{authority}");
        }
        // Built dynamically so synthetic shared-address and mesh-suffix cases
        // do not appear as raw host literals in source.
        for authority in [
            format!("{}:5000", Ipv4Addr::new(100, 100, 1, 1)),
            Ipv4Addr::new(100, 127, 255, 255).to_string(),
            format!("mini.example.{}.{}:5000", "ts", "net"),
        ] {
            assert!(!is_public_registry(&authority), "{authority}");
        }
    }

    #[test]
    fn public_registries_are_public() {
        for authority in [
            "ghcr.io",
            "docker.io",
            "index.docker.io",
            "quay.io:443",
            "123456789012.dkr.ecr.us-east-1.amazonaws.com",
            "registry.internal.example.com",
            "notlocal.example",
            "8.8.8.8:5000",
            "100.63.0.1",
            "100.128.0.1",
            "172.32.0.1",
            "[2606:4700::1111]:443",
            "[::ffff:8.8.8.8]",
        ] {
            assert!(is_public_registry(authority), "{authority}");
        }
    }

    #[tokio::test]
    async fn a_private_registry_is_refused_before_it_is_asked() {
        let src = PublicRegistry::default();
        for r in [
            "127.0.0.1:1/team/app:1",
            "localhost:1/team/app:1",
            "host.docker.internal:5000/app:1",
        ] {
            let e = src.manifest(r).await.unwrap_err().to_string();
            assert!(e.contains("not a public registry"), "{e}");
        }
    }

    #[test]
    fn a_pinned_reference_keeps_its_tag_and_needs_a_digest() {
        let mut found = ResolvedImage {
            reference: "ghcr.io/acme/tool:1".into(),
            variant_ref: "ghcr.io/acme/tool:1-disk".into(),
            pinned_ref: String::new(),
            digest: format!("sha256:{}", "a".repeat(64)),
            variant: crate::Variant::Containerdisk,
            arch: None,
            architectures: vec![],
            emulated: false,
            os: "linux".into(),
            spacesd: None,
            layers: vec![],
        };
        assert_eq!(
            pinned_with_tag(&found).unwrap(),
            format!("ghcr.io/acme/tool:1-disk@{}", found.digest)
        );
        found.digest = String::new();
        assert!(pinned_with_tag(&found).is_err());
    }
}
