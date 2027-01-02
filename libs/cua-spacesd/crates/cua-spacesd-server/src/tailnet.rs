// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Your own tailnet (Tailscale or Headscale) as the identity of callers.
//!
//! A host set up with `cua host setup --tailnet` serves its direct listener
//! on the machine's tailnet address. With this authenticator, a call from
//! a tailnet peer is identified by the tailnet itself: the local
//! `tailscale whois` (the official client, reached as a separate program,
//! never linked) says which user owns the calling node, and the host
//! policy's owner and share lists (by login name, usually an email) decide
//! what that user may do. The tailnet's own ACLs decide who can reach the
//! machine at all, and its identity provider (SSO, MFA) who those users
//! are, so teammates need no env token. A caller the tailnet does not
//! vouch for still can present the env token, as before.
//!
//! The peer address comes from [`PEER_HEADER`], which the server sets on
//! every request from the TCP connection (and strips from what clients
//! send), so a caller cannot claim another address.
//!
//! An address is not something the caller presents: every web page open in a
//! teammate's browser sends from it too. So a request a browser makes for a
//! page of another origin is not identified by it ([`from_untrusted_page`]),
//! and needs a credential of its own (the env token, a ticket).

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use cua_proto::env::v1::{Principal, PrincipalKind};

use crate::auth::{ExternalAuthenticator, ExternalGrant, RelayCaller};
use crate::browser_guard::is_trusted_origin;
use crate::relay_account::{color_for, HostPolicy};

/// The request header the server sets to the TCP peer (`ip:port`).
pub const PEER_HEADER: &str = "x-cua-peer-addr";

/// How long a `whois` answer is reused.
const CACHE: Duration = Duration::from_secs(30);

/// How long `tailscale whois` may take. It asks a daemon on this computer,
/// which answers at once or, when it hangs, never; the caller's request waits
/// for it on a server thread.
const WHOIS_LIMIT: Duration = Duration::from_secs(3);

/// Who owns a tailnet node, per `tailscale whois`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhoIs {
    /// The user's login name (`alice@example.com`, or `tagged-devices`).
    pub login: String,
    /// Display name.
    pub name: String,
    /// The node's tags (a tagged node has no user).
    pub tags: Vec<String>,
}

/// True for Tailscale's address ranges (100.64.0.0/10, fd7a:115c:a1e0::/48),
/// which Headscale uses too.
pub fn is_tailnet(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            a == 100 && (b & 0xc0) == 64
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_tailnet(IpAddr::V4(v4));
            }
            let s = v6.segments();
            s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
        }
    }
}

/// Parses `tailscale whois --json` output.
pub fn parse_whois(json: &str) -> Option<WhoIs> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let profile = v.get("UserProfile")?;
    let login = profile.get("LoginName")?.as_str()?.to_owned();
    let name = profile
        .get("DisplayName")
        .and_then(|n| n.as_str())
        .unwrap_or("")
        .to_owned();
    let tags = v
        .get("Node")
        .and_then(|n| n.get("Tags"))
        .and_then(|t| t.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|t| t.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    Some(WhoIs { login, name, tags })
}

/// The `tailscale` CLI: `CUA_TAILSCALE_BIN`, else `tailscale` on `PATH`,
/// else the macOS app's.
fn tailscale_bins() -> Vec<String> {
    if let Ok(bin) = std::env::var("CUA_TAILSCALE_BIN") {
        if !bin.trim().is_empty() {
            return vec![bin];
        }
    }
    vec![
        "tailscale".into(),
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale".into(),
    ]
}

/// Asks the local tailnet client who owns `peer`.
pub fn whois(peer: SocketAddr) -> Option<WhoIs> {
    whois_with(&tailscale_bins(), peer, WHOIS_LIMIT)
}

/// Asks the first of `bins` that answers, all of them within `limit`.
fn whois_with(bins: &[String], peer: SocketAddr, limit: Duration) -> Option<WhoIs> {
    let deadline = Instant::now() + limit;
    for bin in bins {
        match run_whois(bin, peer, deadline) {
            Ok(Some(out)) => return parse_whois(&String::from_utf8_lossy(&out)),
            Ok(None) => {}
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                tracing::warn!(%bin, %peer, "tailnet identity: whois did not answer in time");
                return None;
            }
            Err(_) => {}
        }
    }
    None
}

/// What `bin whois` printed, or `None` when it failed. One that is still
/// running at `deadline` is ended.
fn run_whois(bin: &str, peer: SocketAddr, deadline: Instant) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::Read as _;
    let mut child = std::process::Command::new(bin)
        .env("TAILSCALE_BE_CLI", "1")
        .args(["whois", "--json", &peer.to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = std::sync::mpsc::channel();
    // On its own thread: a read of the pipe has no time limit.
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = tx.send(stdout.read_to_end(&mut out).map(|_| out));
    });
    let answered = rx
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))
        .and_then(|out| {
            let out = out?;
            // It closed its output, so it is about to exit.
            loop {
                match child.try_wait()? {
                    Some(status) => return Ok(status.success().then_some(out)),
                    None if Instant::now() >= deadline => {
                        return Err(std::io::ErrorKind::TimedOut.into())
                    }
                    None => std::thread::sleep(Duration::from_millis(1)),
                }
            }
        });
    if answered.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    answered
}

struct Cached {
    at: Instant,
    who: Option<WhoIs>,
}

#[derive(Default)]
struct CachedPolicy {
    /// The file the policy was read from, as it was then.
    raw: Option<Vec<u8>>,
    policy: HostPolicy,
}

/// The authenticator a `--tailnet` host installs.
pub struct TailnetAuth {
    policy_file: PathBuf,
    cache: Mutex<HashMap<IpAddr, Cached>>,
    policy: Mutex<CachedPolicy>,
    lookup: Box<dyn Fn(SocketAddr) -> Option<WhoIs> + Send + Sync>,
}

impl TailnetAuth {
    /// Uses the local `tailscale whois` and `policy_file` (the host policy,
    /// re-read when it changes).
    pub fn new(policy_file: PathBuf) -> Self {
        Self::with_lookup(policy_file, whois)
    }

    /// With another lookup (tests).
    pub fn with_lookup(
        policy_file: PathBuf,
        lookup: impl Fn(SocketAddr) -> Option<WhoIs> + Send + Sync + 'static,
    ) -> Self {
        Self {
            policy_file,
            cache: Mutex::new(HashMap::new()),
            policy: Mutex::default(),
            lookup: Box::new(lookup),
        }
    }

    fn policy(&self) -> Result<HostPolicy, String> {
        let path = &self.policy_file;
        // Compared by content, as `RelayAssertionAuth::policy` does: a
        // rewrite of the same size within one timestamp tick must not keep
        // the old policy.
        let raw = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut cache = self.policy.lock().expect("policy");
        if cache.raw.as_deref() != Some(raw.as_slice()) {
            cache.policy =
                serde_json::from_slice(&raw).map_err(|e| format!("{}: {e}", path.display()))?;
            cache.raw = Some(raw);
        }
        Ok(cache.policy.clone())
    }

    fn who(&self, peer: SocketAddr) -> Option<WhoIs> {
        {
            let cache = self.cache.lock().expect("cache");
            if let Some(c) = cache.get(&peer.ip()) {
                if c.at.elapsed() < CACHE {
                    return c.who.clone();
                }
            }
        }
        let who = (self.lookup)(peer);
        let mut cache = self.cache.lock().expect("cache");
        if cache.len() > 4096 {
            cache.clear();
        }
        cache.insert(
            peer.ip(),
            Cached {
                at: Instant::now(),
                who: who.clone(),
            },
        );
        who
    }
}

/// Whether a browser sent this request for a page that may not act as the
/// person in front of it. Browsers name the page in `Origin` on every
/// WebSocket and every request that is not a plain GET, and pages cannot
/// change it; other clients send none. Only this computer's own pages and the
/// app's are trusted. The host's own origin is not: it also serves the apps
/// people share (`/share/*`, which lets those reach themselves).
fn from_untrusted_page(headers: &http::HeaderMap) -> bool {
    headers
        .get_all(http::header::ORIGIN)
        .iter()
        .any(|origin| !origin.to_str().is_ok_and(is_trusted_origin))
}

/// What the tailnet user `login` may do under `policy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoginRole {
    Owner,
    Editor,
    Viewer,
}

/// `None`: this computer is not shared with `login`.
fn login_role(policy: &HostPolicy, login: &str) -> Option<LoginRole> {
    let is = |a: &str| a.eq_ignore_ascii_case(login);
    if !policy.sharing {
        None
    } else if policy.owner_email.as_deref().is_some_and(is)
        || policy.owner.as_deref().is_some_and(is)
    {
        Some(LoginRole::Owner)
    } else if policy.viewers.iter().any(|a| is(a)) {
        Some(LoginRole::Viewer)
    } else if policy.allow.iter().any(|a| is(a)) {
        Some(LoginRole::Editor)
    } else {
        None
    }
}

impl ExternalAuthenticator for TailnetAuth {
    fn link_still_allowed(&self, caller: &RelayCaller) -> Result<bool, String> {
        let policy = self.policy()?;
        let role = login_role(&policy, &caller.account);
        Ok(policy.share_desktop && matches!(role, Some(LoginRole::Owner | LoginRole::Editor)))
    }

    fn share_gateway(&self) -> Result<Option<std::path::PathBuf>, String> {
        let policy = self.policy()?;
        if !policy.sharing {
            return Err("this machine stopped sharing".into());
        }
        Ok(policy.shares.then_some(policy.shares_gateway).flatten())
    }

    fn authenticate(&self, headers: &http::HeaderMap) -> Option<Result<ExternalGrant, String>> {
        let peer: SocketAddr = headers.get(PEER_HEADER)?.to_str().ok()?.parse().ok()?;
        if !is_tailnet(peer.ip()) || from_untrusted_page(headers) {
            return None;
        }
        // A tagged node acts for no user; it can still use the env token.
        let who = self.who(peer).filter(|w| w.tags.is_empty())?;
        let policy = match self.policy() {
            Ok(p) => p,
            // Fail closed on a broken policy (but leave the token path).
            Err(e) => {
                tracing::warn!(error = %e, "tailnet identity: unreadable host policy");
                return None;
            }
        };
        let login = who.login.as_str();
        // Not shared with this user: the env token (if any) decides.
        let role = login_role(&policy, login)?;
        let principal = Principal {
            id: format!("tailnet:{}", login.to_ascii_lowercase()),
            display_name: if who.name.is_empty() {
                login.to_owned()
            } else {
                who.name.clone()
            },
            color: color_for(login),
            kind: PrincipalKind::Human as i32,
        };
        Some(Ok(ExternalGrant {
            principal,
            view_only: role == LoginRole::Viewer,
            host_only: !policy.share_desktop,
            account: Some(RelayCaller {
                account: login.to_owned(),
                email: login.contains('@').then(|| login.to_owned()),
                name: (!who.name.is_empty()).then(|| who.name.clone()),
                user: String::new(),
                role: if role == LoginRole::Owner {
                    "owner"
                } else {
                    "shared"
                }
                .into(),
                relay_role: String::new(),
                // The tailnet vouched for this caller just now (no relay
                // assertion to date it by).
                issued_at: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0),
                teams: Vec::new(),
                space: None,
                phone: None,
                device: None,
            }),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(peer: &str) -> http::HeaderMap {
        let mut h = http::HeaderMap::new();
        h.insert(PEER_HEADER, peer.parse().unwrap());
        h
    }

    fn auth(policy: &str) -> (TailnetAuth, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        std::fs::write(&path, policy).unwrap();
        let a = TailnetAuth::with_lookup(path, |peer| match peer.ip().to_string().as_str() {
            "100.101.1.1" => Some(WhoIs {
                login: "Alice@Example.com".into(),
                name: "Alice".into(),
                tags: vec![],
            }),
            "100.101.1.2" => Some(WhoIs {
                login: "bob@example.com".into(),
                name: "Bob".into(),
                tags: vec![],
            }),
            "100.101.1.3" => Some(WhoIs {
                login: "tagged-devices".into(),
                name: String::new(),
                tags: vec!["tag:ci".into()],
            }),
            "100.101.1.4" => Some(WhoIs {
                login: "carol@example.com".into(),
                name: "Carol".into(),
                tags: vec![],
            }),
            _ => None,
        });
        (a, dir)
    }

    #[test]
    fn the_tailnet_identifies_owners_shares_and_viewers() {
        let (a, _d) = auth(
            r#"{"owner_email":"alice@example.com","allow":["bob@example.com"],"viewers":["carol@example.com"],"tailnet_identity":true}"#,
        );
        let g = a
            .authenticate(&headers("100.101.1.1:5000"))
            .unwrap()
            .unwrap();
        assert_eq!(g.account.as_ref().unwrap().role, "owner");
        assert!(!g.view_only);
        assert_eq!(g.principal.display_name, "Alice");
        let g = a
            .authenticate(&headers("100.101.1.2:5000"))
            .unwrap()
            .unwrap();
        assert_eq!(g.account.unwrap().role, "shared");
        let g = a
            .authenticate(&headers("100.101.1.4:5000"))
            .unwrap()
            .unwrap();
        assert!(g.view_only);
        // A tagged node, an unknown node, a non-tailnet peer and a request
        // without the server's peer header fall back to the env token.
        assert!(a.authenticate(&headers("100.101.1.3:5000")).is_none());
        assert!(a.authenticate(&headers("100.101.9.9:5000")).is_none());
        assert!(a.authenticate(&headers("192.168.1.5:5000")).is_none());
        assert!(a.authenticate(&http::HeaderMap::new()).is_none());
    }

    #[test]
    fn stopping_sharing_and_unlisted_users_get_nothing() {
        let (a, _d) = auth(r#"{"owner_email":"alice@example.com","sharing":false}"#);
        assert!(a.authenticate(&headers("100.101.1.1:5000")).is_none());
        let (a, _d) = auth(r#"{"owner_email":"alice@example.com"}"#);
        assert!(a.authenticate(&headers("100.101.1.2:5000")).is_none());
    }

    /// Alice's laptop, as [`auth`] knows it.
    fn alice() -> String {
        SocketAddr::from((std::net::Ipv4Addr::new(100, 101, 1, 1), 5000)).to_string()
    }

    /// The address is the credential, and every page open in Alice's browser
    /// sends from it.
    #[test]
    fn a_web_page_does_not_act_as_the_person_who_opened_it() {
        let (a, _d) = auth(r#"{"owner_email":"alice@example.com"}"#);
        let from = |origins: &[&str]| {
            let mut h = headers(&alice());
            h.insert(http::header::HOST, "mini:3211".parse().unwrap());
            for origin in origins {
                h.append(http::header::ORIGIN, origin.parse().unwrap());
            }
            a.authenticate(&h).is_some()
        };
        for refused in [
            &["https://evil.example"][..],
            &["null"],
            // The host's own origin serves shared apps next to the API.
            &["http://mini:3211"],
            &["http://localhost:1420", "https://evil.example"],
        ] {
            assert!(!from(refused), "{refused:?}");
        }
        // The CLI and SDKs (no origin), the app, and a local viewer.
        for kept in [&[][..], &["tauri://localhost"], &["http://localhost:1420"]] {
            assert!(from(kept), "{kept:?}");
        }
    }

    /// Same length, same modification time: still a new policy.
    #[test]
    fn a_policy_rewritten_in_place_applies_at_once() {
        let (a, dir) = auth(r#"{"owner_email":"alice@example.com","sharing": true}"#);
        let path = dir.path().join("host.json");
        assert!(a.authenticate(&headers(&alice())).is_some());
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::write(
            &path,
            r#"{"owner_email":"alice@example.com","sharing":false}"#,
        )
        .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert!(a.authenticate(&headers(&alice())).is_none());
        assert!(a.share_gateway().is_err());
    }

    /// A tailnet client that hangs holds up a request for a moment, not for
    /// good; one that answers is still asked.
    #[cfg(unix)]
    #[test]
    fn a_tailnet_client_that_hangs_is_given_up_on() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let script = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path.display().to_string()
        };
        let peer = "192.0.2.1:5000".parse().unwrap();
        let hangs = script("hangs", "exec sleep 20");
        let started = Instant::now();
        assert_eq!(whois_with(&[hangs], peer, Duration::from_millis(300)), None);
        assert!(started.elapsed() < Duration::from_secs(10));

        let fails = script("fails", "exit 1");
        let answers = script(
            "answers",
            r#"echo '{"UserProfile":{"LoginName":"alice@example.com"}}'"#,
        );
        let who = whois_with(&[fails, answers], peer, Duration::from_secs(20)).unwrap();
        assert_eq!(who.login, "alice@example.com");
    }

    #[test]
    fn whois_output_parses() {
        let json = r#"{"Node":{"Name":"laptop.example.ts.net.","Tags":null},
            "UserProfile":{"ID":1,"LoginName":"alice@example.com","DisplayName":"Alice"}}"#;
        let w = parse_whois(json).unwrap();
        assert_eq!(w.login, "alice@example.com");
        assert!(w.tags.is_empty());
        assert!(is_tailnet("100.64.0.1".parse().unwrap()));
        assert!(is_tailnet("fd7a:115c:a1e0::1".parse().unwrap()));
        assert!(!is_tailnet("100.128.0.1".parse().unwrap()));
        assert!(!is_tailnet("10.0.0.1".parse().unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn whois_sets_tailscale_be_cli() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("tailscale");
        std::fs::write(
            &script,
            r#"#!/bin/sh
if [ "$TAILSCALE_BE_CLI" != "1" ]; then
    echo "The Tailscale GUI failed to start: Cannot run Tailscale GUI. Another instance is already running."
    exit 0
fi
echo '{"Node":{"Name":"laptop.example.ts.net.","Tags":null},"UserProfile":{"ID":1,"LoginName":"alice@example.com","DisplayName":"Alice"}}'
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let peer: SocketAddr = "100.101.1.1:50000".parse().unwrap();
        let who = whois_with(&[script.to_string_lossy().into_owned()], peer, WHOIS_LIMIT).unwrap();
        assert_eq!(who.login, "alice@example.com");
        assert_eq!(who.name, "Alice");
    }
}
