//! The host's own CA certificates in the built-in Linux runtime's VM.
//!
//! A TLS-inspecting proxy (Cloudflare WARP, Zscaler, ...) signs every HTTPS
//! connection again with a CA the owner or their organisation trusts on this
//! Mac. The VM only has the public roots, so without that CA every image
//! pull in it fails with `x509: certificate signed by unknown authority`.
//!
//! * **Which certificates.** CA certificates this Mac's admin or user trust
//!   settings trust for TLS without conditions ([`trusted`]). Being in a
//!   keychain is not enough, a certificate denied anywhere is never taken,
//!   and trust limited to one host name or app is left out because the VM
//!   cannot keep that limit. Apple's own roots are not looked at.
//! * **How they get there.** Decoded, checked and encoded again here, then
//!   sent on the standard input of a fixed script ([`GUEST_SCRIPT`]); no
//!   certificate text is ever part of a command.
//! * **When.** At the VM's boot, once per process for a VM already running,
//!   and when a pull fails for want of trust. [`needed`] skips the VM when
//!   nothing changed: a Mac with no such CA never runs anything in it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use base64::Engine as _;
use sha2::Digest as _;

use crate::error::{Result, VmmError};

const SECURITY: &str = "/usr/bin/security";
const SYSTEM_KEYCHAIN: &str = "/Library/Keychains/System.keychain";
/// Seconds one `security` command may take (it normally takes about 0.02).
const SECURITY_SECS: u64 = 20;

/// The most certificates the VM gets, and the largest one (DER bytes).
const MAX_CERTS: usize = 128;
const MAX_CERT_BYTES: usize = 32 << 10;
/// The most output of one `security` command that is read.
const MAX_LISTING_BYTES: usize = 16 << 20;

/// Kept in the VM's own directory, so it goes with the VM: the
/// [`HostCas::id`] the VM has, or [`PENDING`]. Absent: it never got any.
pub(super) const MARKER: &str = "cua-host-ca";
/// The marker while a change is not known to be in effect in the VM.
pub(super) const PENDING: &str = "pending";

/// The CA certificates (DER) this host trusts for TLS beyond the public
/// roots: sorted by fingerprint, each once.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct HostCas(Vec<Vec<u8>>);

impl HostCas {
    fn new(certs: impl IntoIterator<Item = Vec<u8>>) -> Self {
        let sorted: BTreeMap<_, _> = certs
            .into_iter()
            .map(|c| (sha2::Sha256::digest(&c), c))
            .collect();
        if sorted.len() > MAX_CERTS {
            tracing::warn!(
                found = sorted.len(),
                kept = MAX_CERTS,
                "too many CA certificates trusted on this Mac for the built-in Linux runtime"
            );
        }
        Self(sorted.into_values().take(MAX_CERTS).collect())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Names this exact set, whatever order the keychains listed it in.
    pub(super) fn id(&self) -> String {
        let mut h = sha2::Sha256::new();
        for c in &self.0 {
            h.update((c.len() as u64).to_be_bytes());
            h.update(c);
        }
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    /// What [`GUEST_SCRIPT`] reads: the number of certificates, so a cut-off
    /// transfer is refused, then each as PEM.
    pub(super) fn payload(&self) -> Vec<u8> {
        let mut out = format!("{}\n", self.0.len());
        for c in &self.0 {
            out.push_str(&to_pem(c));
        }
        out.into_bytes()
    }
}

/// Whether the VM has to be asked at all: `marker` is what it is known to
/// have ([`MARKER`]). `recheck` asks a VM that should already trust the
/// certificates and yet refused one.
pub(super) fn needed(marker: Option<&str>, cas: &HostCas, recheck: bool) -> bool {
    match marker.map(str::trim) {
        None => !cas.is_empty(),
        Some(m) => m != cas.id() || (recheck && !cas.is_empty()),
    }
}

/// Run in the VM as root, with [`HostCas::payload`] on its standard input:
/// makes `cua-host-*.crt` exactly those certificates and rebuilds the CA
/// bundle. Docker and containerd read the bundle when they start, so they
/// are restarted, but only when something changed and no container runs (a
/// restart would stop it). It prints `unchanged`, `restarted` or `deferred`;
/// a `pending` file makes the next run finish what this one did not.
pub(super) const GUEST_SCRIPT: &str = r#"set -eu
umask 022
share=/usr/local/share
state=/var/lib/cua-host-ca
mkdir -p "$share/ca-certificates" "$state"
exec 9>"$state/lock"
flock 9
new=$(mktemp -d "$share/.cua-host-ca.XXXXXX")
trap 'rm -rf "$new"' EXIT
# Exits (through the trap above) instead of going on without "$new".
trap 'exit 1' HUP INT TERM
awk -v dir="$new" '
NR == 1 { want = $0 + 0; next }
/^-----BEGIN CERTIFICATE-----$/ { begun++; file = sprintf("%s/cua-host-%03d.crt", dir, begun) }
file != "" { print > file }
/^-----END CERTIFICATE-----$/ { ended++; close(file); file = "" }
END { exit !(NR > 0 && begun + 0 == want && ended + 0 == want) }
'
cd "$share/ca-certificates"
changed=
for f in "$new"/cua-host-*.crt; do
  [ -e "$f" ] || continue
  cmp -s "$f" "${f##*/}" || changed=1
done
for f in cua-host-*.crt; do
  [ -e "$f" ] || continue
  [ -e "$new/$f" ] || changed=1
done
if [ -n "$changed" ]; then
  : > "$state/pending"
  for f in cua-host-*.crt; do
    [ -e "$f" ] || continue
    [ -e "$new/$f" ] || rm -f "$f"
  done
  for f in "$new"/cua-host-*.crt; do
    [ -e "$f" ] || continue
    mv -f "$f" "${f##*/}"
  done
fi
if [ ! -e "$state/pending" ]; then
  echo unchanged
  exit 0
fi
update-ca-certificates --fresh >/dev/null
# On its own line, so a `docker ps` that fails ends the script here: not
# knowing what runs is no reason to stop it.
if systemctl is-active --quiet docker; then
  running=$(docker ps -q --filter status=running --filter status=paused --filter status=restarting)
  if [ -n "$running" ]; then
    echo deferred
    exit 0
  fi
fi
# Without this, restarts close together (the boot does some too) reach
# systemd's start limit and Docker stays down.
systemctl reset-failed containerd docker docker.socket 2>/dev/null || true
systemctl restart containerd docker
rm -f "$state/pending"
echo restarted
"#;

/// The CA certificates this Mac trusts for TLS beyond Apple's own roots.
/// An error means they could not be read, never that there are none.
pub(super) async fn host_cas() -> Result<HostCas> {
    if !cfg!(target_os = "macos") {
        return Ok(HostCas::default());
    }
    let dir = tempfile::tempdir()?;
    let admin = trust_settings(&["-d"], &dir.path().join("admin.plist")).await?;
    let user = trust_settings(&[], &dir.path().join("user.plist")).await?;
    let wanted = trusted(&[admin, user]);
    if wanted.is_empty() {
        return Ok(HostCas::default());
    }
    let mut listing = security(&["find-certificate", "-a", "-p", SYSTEM_KEYCHAIN]).await?;
    // The user's own keychains; one that cannot be read has no say in the
    // certificates the admin trusts.
    match security(&["find-certificate", "-a", "-p"]).await {
        Ok(more) => {
            listing.push('\n');
            listing.push_str(&more);
        }
        Err(e) => tracing::warn!("reading the CA certificates in the user's keychains: {e}"),
    }
    Ok(select(&listing, &wanted))
}

/// The CA certificates in `listing` (PEM) whose fingerprint is in `wanted`.
fn select(listing: &str, wanted: &BTreeSet<String>) -> HostCas {
    HostCas::new(
        pem_certificates(listing)
            .into_iter()
            .filter(|der| wanted.contains(&fingerprint(der)) && is_current_ca(der)),
    )
}

/// One trust domain's settings (`security trust-settings-export`).
async fn trust_settings(domain: &[&str], to: &Path) -> Result<BTreeMap<String, Trust>> {
    let file = to.to_string_lossy();
    let mut args = vec!["trust-settings-export"];
    args.extend(domain);
    args.push(&file);
    match security(&args).await {
        Ok(_) => read_trust_settings(&std::fs::read(to)?),
        // macOS's answer for a domain that never had any.
        Err(e) if e.to_string().contains("No Trust Settings were found") => Ok(BTreeMap::new()),
        Err(e) => Err(e),
    }
}

async fn security(args: &[&str]) -> Result<String> {
    let mut c = tokio::process::Command::new(SECURITY);
    c.args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(std::time::Duration::from_secs(SECURITY_SECS), c.output())
        .await
        .map_err(|_| VmmError::other(format!("security {} timed out", args[0])))??;
    if !out.status.success() {
        return Err(VmmError::other(format!(
            "security {}: {}",
            args[0],
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    if out.stdout.len() > MAX_LISTING_BYTES {
        return Err(VmmError::other(format!(
            "security {} listed more than {MAX_LISTING_BYTES} bytes",
            args[0]
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// What one domain's trust settings say about a certificate as a TLS root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Trust {
    /// Trusted for TLS, without conditions.
    Trusted,
    /// Denied, for TLS or anything else.
    Denied,
    /// Neither, or trusted only under conditions the VM cannot keep.
    Unstated,
}

/// Fingerprints trusted in some domain and denied in none.
fn trusted(domains: &[BTreeMap<String, Trust>]) -> BTreeSet<String> {
    let with = |t: Trust| {
        domains
            .iter()
            .flatten()
            .filter(move |(_, v)| **v == t)
            .map(|(k, _)| k.clone())
    };
    let denied: BTreeSet<String> = with(Trust::Denied).collect();
    with(Trust::Trusted)
        .filter(|k| !denied.contains(k))
        .collect()
}

/// Reads an exported trust settings property list: certificates by their
/// SHA-1 fingerprint (uppercase hex), as macOS keys them.
fn read_trust_settings(bytes: &[u8]) -> Result<BTreeMap<String, Trust>> {
    let bad = || VmmError::other("this Mac's certificate trust settings could not be read");
    let doc = plist::Value::from_reader(std::io::Cursor::new(bytes)).map_err(|_| bad())?;
    let list = doc
        .as_dictionary()
        .and_then(|d| d.get("trustList"))
        .and_then(|l| l.as_dictionary())
        .ok_or_else(bad)?;
    Ok(list
        .iter()
        .map(|(k, v)| (k.to_ascii_uppercase(), entry_trust(v)))
        .collect())
}

/// One certificate's settings. No settings at all means "always trust"
/// (SecTrustSettings.h). Anything unreadable counts as denied.
fn entry_trust(entry: &plist::Value) -> Trust {
    let Some(entry) = entry.as_dictionary() else {
        return Trust::Denied;
    };
    let rules = match entry.get("trustSettings") {
        None => return Trust::Trusted,
        Some(v) => match v.as_array() {
            Some(a) if a.is_empty() => return Trust::Trusted,
            Some(a) => a,
            None => return Trust::Denied,
        },
    };
    let mut out = Trust::Unstated;
    for rule in rules {
        match rule.as_dictionary().map_or(Trust::Denied, rule_trust) {
            Trust::Denied => return Trust::Denied,
            Trust::Trusted => out = Trust::Trusted,
            Trust::Unstated => {}
        }
    }
    out
}

fn rule_trust(rule: &plist::Dictionary) -> Trust {
    /// 1.2.840.113635.100.1.3, Apple's TLS policy, as the settings store it.
    const TLS_POLICY: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x63, 0x64, 0x01, 0x03];
    // kSecTrustSettingsResult: 1 trust as a root (also when absent), 2 trust
    // like a root, 3 deny, 4 unspecified.
    match rule.get("kSecTrustSettingsResult") {
        None => {}
        Some(v) => match v.as_signed_integer() {
            Some(1 | 2) => {}
            Some(4) => return Trust::Unstated,
            _ => return Trust::Denied,
        },
    }
    // A key not known here (a host name, an app, a key usage) is a condition.
    let unconditional = rule.keys().all(|k| {
        matches!(
            k.as_str(),
            "kSecTrustSettingsResult"
                | "kSecTrustSettingsPolicy"
                | "kSecTrustSettingsPolicyName"
                | "kSecTrustSettingsAllowedError"
        )
    });
    let for_tls = rule
        .get("kSecTrustSettingsPolicy")
        .is_none_or(|p| p.as_data() == Some(TLS_POLICY))
        && rule
            .get("kSecTrustSettingsPolicyName")
            .is_none_or(|n| n.as_string() == Some("sslServer"));
    if unconditional && for_tls {
        Trust::Trusted
    } else {
        Trust::Unstated
    }
}

const PEM_BEGIN: &str = "-----BEGIN CERTIFICATE-----";
const PEM_END: &str = "-----END CERTIFICATE-----";

/// The certificates (DER) in `text`: whole `CERTIFICATE` blocks of plain
/// base64 lines holding exactly one X.509 certificate. Anything else is
/// skipped.
fn pem_certificates(text: &str) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut body: Option<String> = None;
    for line in text.lines() {
        if line == PEM_BEGIN {
            body = Some(String::new());
        } else if line == PEM_END {
            out.extend(body.take().and_then(|b| decode_certificate(&b)));
        } else if let Some(b) = body.as_mut() {
            let base64 = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/' | b'=');
            if line.bytes().all(base64) && b.len() + line.len() <= MAX_CERT_BYTES * 4 / 3 + 4 {
                b.push_str(line);
            } else {
                body = None;
            }
        }
    }
    out
}

fn decode_certificate(body: &str) -> Option<Vec<u8>> {
    let der = base64::engine::general_purpose::STANDARD
        .decode(body)
        .ok()?;
    let whole = x509_parser::parse_x509_certificate(&der).is_ok_and(|(rest, _)| rest.is_empty());
    (whole && der.len() <= MAX_CERT_BYTES).then_some(der)
}

/// Whether a certificate may sign others and has not expired: a trusted
/// server certificate, or an old CA left in the keychain, is no use to the VM.
///
/// Not `validity().is_valid()`: that also refuses one that is not valid yet,
/// which the VM should have by the time it is.
fn is_current_ca(der: &[u8]) -> bool {
    x509_parser::parse_x509_certificate(der).is_ok_and(|(_, c)| {
        c.is_ca() && c.validity().not_after >= x509_parser::time::ASN1Time::now()
    })
}

/// The SHA-1 fingerprint macOS keys trust settings by.
fn fingerprint(der: &[u8]) -> String {
    use sha1::Digest as _;
    sha1::Sha1::digest(der)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect()
}

fn to_pem(der: &[u8]) -> String {
    let body = base64::engine::general_purpose::STANDARD.encode(der);
    let mut out = format!("{PEM_BEGIN}\n");
    for line in body.as_bytes().chunks(64) {
        out.extend(line.iter().map(|b| char::from(*b)));
        out.push('\n');
    }
    out.push_str(PEM_END);
    out.push('\n');
    out
}

#[cfg(test)]
#[path = "managed_ca_tests.rs"]
pub(super) mod tests;
