// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua share` links through the relay: share origins, the browser
//! sign-in, anonymous public links and their rate limits.
//!
//! # Share origins
//!
//! In host mode (`CUA_RELAY_HOST_DOMAIN`) every share gets its own origin,
//! one DNS label under the host domain:
//!
//! - `s<16 hex>-<machine hex>.<domain>`: a private or team share. The 16 hex
//!   are the share id; the machine hex is the share label of the machine
//!   that serves it ([`crate::directory::MachineRecord::share_label`]).
//! - `p<40 hex>-<machine hex>.<domain>`: a public share. The 40 hex are its
//!   token (160 bits), so the origin is itself the unguessable link.
//!
//! The relay rewrites the path to `/share/<id>/<path>` (private) or
//! `/share/pub/<token>/<path>` (public) for the machine, whose spacesd
//! hands it to the cua daemon's share gateway. The shared app sees its own
//! root, so root-relative links work, and one share's cookies and storage
//! never reach another share or the machine's own origin.
//!
//! # Browser sign-in
//!
//! A phone has no cua client to carry an account token, so a browser opening
//! a private share origin without a credential is sent through an OIDC
//! authorization-code + PKCE sign-in (`/v1/web/login`, `/v1/web/callback`,
//! both on the relay's own origin) and comes back to the share origin's
//! `/_cua/session` with a one-time, 60-second, relay-signed code. That
//! endpoint trades the code for an HttpOnly, host-only `cua_share_session`
//! cookie: a relay-signed identity bound to the machine, the share id and
//! the share's host, valid for at most 12 hours. The relay accepts it as the
//! account credential for that one private share origin and nowhere else
//! (never a public share, the bare machine origin, path mode, gRPC or any
//! other route), and runs the same machine-role, team and revocation
//! checks it runs for a bearer token on every request.
//!
//! **Where a sign-in returns.** Only to a private share origin with the
//! scheme of the configured public URL, on that scheme's default port (the
//! links the relay publishes) or the public URL's own port. Any other port
//! of a share host can belong to someone else: public TCP shares hand out
//! ports on the same names. The URL is rebuilt from the checked parts.
//!
//! **One browser, start to finish.** The relay keeps nothing for a started
//! sign-in; the browser does, in two short-lived HttpOnly cookies:
//!
//! - on the share origin, a random secret, whose hash (`bind`) travels
//!   through the sign-in into the login code. `/_cua/session` takes a code
//!   only from the browser that holds the secret, so a leaked code is
//!   useless and nobody can sign another browser in as themselves;
//! - on the relay's origin, the relay-signed sign-in itself ([`LoginClaims`]),
//!   which the callback requires next to the matching `state`.
//!
//! Each sign-in has its own cookies, so several tabs can sign in at once. On
//! https every cookie has the `__Host-` prefix: the relay and all shares are
//! sibling hosts, and without it one share's page could set a cookie for the
//! others with `Domain=`.
//!
//! **Device enrollment.** A browser has no enrolled device, so a share
//! session skips the device-enrollment gate. That is a deliberate decision,
//! limited to this one cookie on this one origin: the cookie reaches only
//! the HTTP of a share the owner chose to hand out, never a desktop, a
//! shell or any gRPC; and the sign-in itself is the account's own OIDC
//! login (with whatever second factor the realm demands).

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::extract::{Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq as _;

use crate::assertion::now_secs;
use crate::oidc::{Identity, OrgClaim};
use crate::server::Relay;

/// The cookie that carries a share session (`__Host-` prefixed on https).
pub const SESSION_COOKIE: &str = "cua_share_session";
/// The share origin's endpoint that trades a login code for the cookie.
pub const SESSION_PATH: &str = "/_cua/session";
/// How long a share session lasts at most.
pub const SESSION_TTL_SECS: u64 = 12 * 3600;
/// How long a login code lives.
const CODE_TTL_SECS: u64 = 60;
/// How long a started login waits for the identity provider.
const LOGIN_TTL_SECS: u64 = 600;
/// The share origin's cookie with the secret of a started sign-in; the name
/// ends in the start of its `bind`.
const START_COOKIE: &str = "cua_share_start_";
/// The relay origin's cookie with the signed sign-in; the name ends in the
/// start of its `state`.
const LOGIN_COOKIE: &str = "cua_share_login_";
/// Hex characters of `bind` or `state` in a cookie name.
const COOKIE_ID_LEN: usize = 8;
/// Unfinished sign-ins one browser holds on the relay's origin; a new one
/// drops the oldest, which keeps the `Cookie` header small.
const MAX_LOGIN_COOKIES: usize = 4;
/// Longest path and query a sign-in returns to (it has to fit in a cookie);
/// past that it returns to the share's root.
const MAX_RETURN_LEN: usize = 1024;
/// Most rate-limit buckets kept per kind.
const MAX_BUCKETS: usize = 20_000;
const TYP_LOGIN: &str = "cua-share-login";
const TYP_PKCE: &str = "cua-share-pkce";
const TYP_CODE: &str = "cua-share-code";
const TYP_SESSION: &str = "cua-share-session";

/// The browser sign-in's OIDC client. Without it the sign-in endpoints do
/// not exist and a browser without a token is refused with 401, as before.
#[derive(Debug, Clone)]
pub struct ShareWebConfig {
    /// OIDC client id registered for `<public url>/v1/web/callback`.
    pub client_id: String,
    /// Client secret, for a confidential client (public clients use PKCE
    /// alone).
    pub client_secret: Option<String>,
}

/// Rate limits for anonymous (public share) requests: a token bucket per
/// client address and one per machine.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShareLimits {
    /// Sustained requests per second per client address.
    pub per_ip_rps: f64,
    /// Burst per client address.
    pub per_ip_burst: f64,
    /// Sustained requests per second per machine, all addresses together.
    pub per_machine_rps: f64,
    /// Burst per machine.
    pub per_machine_burst: f64,
}

impl Default for ShareLimits {
    fn default() -> Self {
        Self {
            per_ip_rps: 20.0,
            per_ip_burst: 60.0,
            per_machine_rps: 200.0,
            per_machine_burst: 600.0,
        }
    }
}

/// Kind of a share link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareKind {
    /// Private or team: needs a verified account.
    Private,
    /// Public: the token is the credential.
    Public,
}

/// A share origin label, parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareLabel {
    /// Private or public.
    pub kind: ShareKind,
    /// The share id (private) or token (public), lowercase hex.
    pub sid: String,
    /// The serving machine's share label.
    pub machine_label: String,
}

fn is_hex(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether `label` can be a machine's share label: 12 to 16 lowercase hex
/// characters, so every share origin fits in one DNS label.
pub fn is_machine_label(label: &str) -> bool {
    (12..=16).contains(&label.len()) && is_hex(label)
}

/// The share label clients that predate relay-issued labels derive from a
/// machine id: its first 16 characters. `None` when those are not a label.
pub fn derived_label(machine_id: &str) -> Option<String> {
    let label: String = machine_id.chars().take(16).collect();
    is_machine_label(&label).then_some(label)
}

/// Parses `s<16 hex>-<machine hex>` / `p<40 hex>-<machine hex>`.
pub fn parse_label(label: &str) -> Option<ShareLabel> {
    if label.len() > 63 {
        return None;
    }
    let (kind, sid_len) = match label.as_bytes().first()? {
        b's' => (ShareKind::Private, 16),
        b'p' => (ShareKind::Public, 40),
        _ => return None,
    };
    let rest = &label[1..];
    let (sid, machine) = rest.split_once('-')?;
    (sid.len() == sid_len && is_hex(sid) && machine.len() >= 12 && is_hex(machine)).then(|| {
        ShareLabel {
            kind,
            sid: sid.to_owned(),
            machine_label: machine.to_owned(),
        }
    })
}

/// The path the machine sees for a request on a share origin.
pub fn machine_path(label: &ShareLabel, path: &str, query: Option<&str>) -> String {
    let base = match label.kind {
        ShareKind::Private => format!("/share/{}", label.sid),
        ShareKind::Public => format!("/share/pub/{}", label.sid),
    };
    let path = if path.is_empty() { "/" } else { path };
    match query {
        Some(q) => format!("{base}{path}?{q}"),
        None => format!("{base}{path}"),
    }
}

/// Share kind and id of a machine path (`/share/pub/<token>/…`,
/// `/share/<id>/…`), for requests that did not come in on a share origin.
pub fn share_of_path(path: &str) -> Option<(ShareKind, String)> {
    let rest = path.strip_prefix("/share/")?;
    if let Some(public) = rest.strip_prefix("pub/") {
        let token = public.split('/').next().unwrap_or("");
        return Some((ShareKind::Public, token.to_owned()));
    }
    let sid = rest.split('/').next().unwrap_or("");
    Some((ShareKind::Private, sid.to_owned()))
}

struct Bucket {
    tokens: f64,
    last: Instant,
}

/// Token buckets by key, at most [`MAX_BUCKETS`]. New and recently used ones
/// are in `current`; when that is half the limit it becomes `previous` and
/// the old `previous` is dropped. So no request ever scans the table, and a
/// flood of new keys only pushes out buckets that were not used meanwhile.
#[derive(Default)]
struct BucketTable {
    current: HashMap<String, Bucket>,
    previous: HashMap<String, Bucket>,
}

impl BucketTable {
    fn take(&mut self, key: &str, rps: f64, burst: f64, now: Instant) -> Result<(), Duration> {
        if !self.current.contains_key(key) {
            let bucket = self.previous.remove(key).unwrap_or(Bucket {
                tokens: burst,
                last: now,
            });
            if self.current.len() >= MAX_BUCKETS / 2 {
                self.previous = std::mem::take(&mut self.current);
            }
            self.current.insert(key.to_owned(), bucket);
        }
        let bucket = self.current.get_mut(key).expect("bucket");
        let elapsed = now.saturating_duration_since(bucket.last).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * rps).min(burst);
        bucket.last = now;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            Ok(())
        } else {
            Err(Duration::from_secs_f64(
                ((1.0 - bucket.tokens) / rps).max(0.05),
            ))
        }
    }
}

#[derive(Default)]
struct Buckets {
    by_ip: BucketTable,
    by_machine: BucketTable,
}

/// The rate-limit key of a client address: an IPv4 address itself (also when
/// written as IPv4-mapped IPv6), an IPv6 address its /64, the least one
/// customer gets. Anything else is its own key.
pub(crate) fn ip_rate_key(client: &str) -> String {
    let Ok(IpAddr::V6(v6)) = client.parse::<IpAddr>() else {
        return client.to_owned();
    };
    if let Some(v4) = v6.to_ipv4_mapped() {
        return v4.to_string();
    }
    let prefix = std::net::Ipv6Addr::from_bits(v6.to_bits() & !u128::from(u64::MAX));
    format!("{prefix}/64")
}

/// The relay's share state.
pub struct ShareState {
    used_codes: Mutex<HashMap<String, u64>>,
    buckets: Mutex<Buckets>,
    viewer: crate::viewer::ViewerLimits,
    discovery: tokio::sync::OnceCell<(String, String)>,
    http: reqwest::Client,
}

impl Default for ShareState {
    fn default() -> Self {
        Self {
            used_codes: Mutex::default(),
            buckets: Mutex::default(),
            viewer: crate::viewer::ViewerLimits::default(),
            discovery: tokio::sync::OnceCell::new(),
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(3))
                .timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("http client"),
        }
    }
}

/// Claims of a login code or a share session (told apart by the token
/// type, `typ`, which only the relay's key signs).
#[derive(Debug, Serialize, Deserialize)]
struct SessionClaims {
    sub: String,
    acct: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(default)]
    orgs: Vec<(String, Option<String>, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auth_time: Option<u64>,
    /// When the account token of the sign-in was issued: the session is no
    /// younger than that (see [`crate::erasure`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    issued_at: Option<u64>,
    #[serde(default)]
    mfa: bool,
    /// The machine id the share lives on.
    mid: String,
    /// The share id.
    sid: String,
    /// The share origin's authority ([`Relay::share_authority`]).
    host: String,
    /// Login codes: hash of the secret in the browser's start cookie.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bind: Option<String>,
    iat: u64,
    exp: u64,
    jti: String,
}

impl SessionClaims {
    fn new(who: &Identity, mid: &str, sid: &str, host: &str, ttl: u64) -> Self {
        let now = now_secs();
        Self {
            sub: who.user.clone(),
            acct: who.account.clone(),
            email: who.email.clone(),
            name: who.name.clone(),
            orgs: who
                .orgs
                .iter()
                .map(|o| (o.alias.clone(), o.id.clone(), o.role.to_owned()))
                .collect(),
            auth_time: who.auth_time,
            issued_at: who.issued_at,
            mfa: who.mfa,
            mid: mid.to_owned(),
            sid: sid.to_owned(),
            host: host.to_ascii_lowercase(),
            bind: None,
            iat: now,
            exp: now + ttl,
            jti: crate::os_random_hex(16),
        }
    }

    fn identity(&self) -> Identity {
        Identity {
            user: self.sub.clone(),
            account: self.acct.clone(),
            email: self.email.clone(),
            name: self.name.clone(),
            auth_time: self.auth_time,
            issued_at: self.issued_at,
            mfa: self.mfa,
            azp: None,
            orgs: self
                .orgs
                .iter()
                .map(|(alias, id, role)| OrgClaim {
                    alias: alias.clone(),
                    id: id.clone(),
                    role: match role.as_str() {
                        "owner" => "owner",
                        "admin" => "admin",
                        _ => "member",
                    },
                })
                .collect(),
        }
    }

    fn live(&self) -> bool {
        live(self.iat, self.exp)
    }
}

fn live(iat: u64, exp: u64) -> bool {
    let now = now_secs();
    exp > now && iat <= now + crate::assertion::LEEWAY_SECS
}

/// A started sign-in, kept by the browser in the login cookie.
#[derive(Debug, Serialize, Deserialize)]
struct LoginClaims {
    /// The `state` sent to the identity provider.
    state: String,
    /// Where it returns: the share origin's authority, and the path there.
    host: String,
    to: String,
    /// Hash of the secret in the share origin's start cookie.
    bind: String,
    iat: u64,
    exp: u64,
}

/// Where a sign-in returns to, checked by [`Relay::valid_return`].
struct ReturnTo {
    /// The share origin's authority ([`Relay::share_authority`]).
    authority: String,
    /// Path and query.
    to: String,
}

/// What the configured public URL says about the relay's origins.
struct PublicOrigin {
    scheme: &'static str,
    default_port: u16,
    port: u16,
}

/// What the cookie of a request says.
#[derive(Debug)]
pub enum Cookie {
    /// No share cookie.
    Absent,
    /// A valid session for this machine, share and host.
    Valid(Identity),
    /// A cookie that is forged, expired, for another share or of an erased
    /// account.
    Invalid,
}

/// The value of cookie `name` in a `Cookie` header set.
fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v)
}

/// The cookies of a request named `<prefix><id>`, in the order sent (the
/// oldest first, RFC 6265).
fn cookie_names(headers: &HeaderMap, prefix: &str) -> Vec<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .filter(|(k, _)| {
            k.strip_prefix(prefix)
                .is_some_and(|id| is_hex_of(id, COOKIE_ID_LEN))
        })
        .map(|(k, _)| k.to_owned())
        .collect()
}

/// Whether `name` is one of the relay's own cookies on a share origin.
fn is_relay_cookie(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let name = name.strip_prefix("__host-").unwrap_or(&name);
    name == SESSION_COOKIE || name.starts_with(START_COOKIE)
}

/// Whether `s` is `len` lowercase hex characters.
fn is_hex_of(s: &str, len: usize) -> bool {
    s.len() == len && is_hex(s)
}

fn sha256_hex(data: &str) -> String {
    hex::encode(ring::digest::digest(&ring::digest::SHA256, data.as_bytes()))
}

fn same_secret(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

fn add_cookie(response: &mut Response, cookie: &str) {
    if let Ok(v) = HeaderValue::from_str(cookie) {
        response.headers_mut().append(header::SET_COOKIE, v);
    }
}

/// Removes the relay's own cookies from the request's `Cookie` headers, so
/// the shared app never sees them.
pub fn strip_session_cookie(headers: &mut HeaderMap) {
    let kept: Vec<String> = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .map(str::trim)
        .filter(|p| !p.is_empty() && !p.split_once('=').is_some_and(|(k, _)| is_relay_cookie(k)))
        .map(str::to_owned)
        .collect();
    headers.remove(header::COOKIE);
    if !kept.is_empty() {
        if let Ok(v) = HeaderValue::from_str(&kept.join("; ")) {
            headers.insert(header::COOKIE, v);
        }
    }
}

/// Rewrites a share app's `Set-Cookie` headers so they cannot reach beyond
/// the share's own origin: `Domain` is dropped (host-only), and the relay's
/// own cookies cannot be set or cleared by the app.
pub fn sanitize_set_cookies(headers: &mut HeaderMap) {
    let cookies: Vec<String> = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok().map(str::to_owned))
        .collect();
    headers.remove(header::SET_COOKIE);
    for cookie in cookies {
        let mut parts = cookie.split(';');
        let first = parts.next().unwrap_or("").trim();
        let name = first.split_once('=').map(|(k, _)| k.trim()).unwrap_or("");
        if name.is_empty() || is_relay_cookie(name) {
            continue;
        }
        let mut out = vec![first.to_owned()];
        for attr in parts {
            let a = attr.trim();
            if a.to_ascii_lowercase().starts_with("domain") {
                continue;
            }
            out.push(a.to_owned());
        }
        if let Ok(v) = HeaderValue::from_str(&out.join("; ")) {
            headers.append(header::SET_COOKIE, v);
        }
    }
}

/// True when a browser is navigating (it asked for a page).
pub fn is_page_navigation(method: &axum::http::Method, headers: &HeaderMap) -> bool {
    (method == axum::http::Method::GET || method == axum::http::Method::HEAD)
        && headers
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|a| a.contains("text/html"))
}

fn same_path_ok(to: &str) -> bool {
    to.starts_with('/')
        && !to.starts_with("//")
        && !to.contains('\\')
        && !to.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn pkce_challenge(verifier: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest.as_ref())
}

fn page(status: StatusCode, message: &str) -> Response {
    let body = format!(
        "<!doctype html><meta charset=utf-8><meta name=viewport content=\"width=device-width\">\
         <title>Cua</title><p style=\"font:16px system-ui;margin:3em auto;max-width:28em;padding:0 1em\">{message}</p>"
    );
    (
        status,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        body,
    )
        .into_response()
}

fn redirect(location: &str) -> Response {
    let mut r = Response::new(axum::body::Body::empty());
    *r.status_mut() = StatusCode::FOUND;
    if let Ok(v) = HeaderValue::from_str(location) {
        r.headers_mut().insert(header::LOCATION, v);
    }
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    r
}

impl Relay {
    /// The part of `host` before the host domain (`None` outside host mode
    /// or for a foreign host). Any port: the relay treats its hosts alike
    /// wherever a request came in. Sign-in checks the port on its own
    /// ([`Self::share_authority`]).
    pub(crate) fn host_label(&self, host: &str) -> Option<String> {
        let domain = self.config.host_domain.as_deref()?;
        let host = host.split(':').next()?.to_ascii_lowercase();
        Some(host.strip_suffix(domain)?.strip_suffix('.')?.to_owned())
    }

    /// The share label a request's `Host` names, with the machine it
    /// resolves to: the registered one that holds exactly that share label,
    /// else the one connected with a static relay token (which has no
    /// directory record) whose id derives it. `None`: not a share origin, or
    /// the label names no machine.
    pub(crate) fn share_origin(&self, host: &str) -> Option<(ShareLabel, String)> {
        let label = parse_label(&self.host_label(host)?)?;
        let id = self
            .directory
            .id_for_share_label(&label.machine_label)
            .or_else(|| self.static_id_for_share_label(&label.machine_label))?;
        Some((label, id))
    }

    /// True when `host` is syntactically a share origin of this relay
    /// (whatever the machine resolves to), so the relay serves nothing of
    /// its own there.
    pub(crate) fn is_share_host(&self, host: &str) -> bool {
        self.host_label(host)
            .and_then(|l| parse_label(&l))
            .is_some()
    }

    /// Whether the browser sign-in is configured (it also needs a public
    /// URL, so the login lives on the relay's own origin).
    pub(crate) fn share_web_enabled(&self) -> bool {
        self.config.share_web.is_some()
            && self.public_origin().is_some()
            && self.config.host_domain.is_some()
            && self.config.oidc.is_some()
    }

    /// The configured public URL's scheme and ports (`None`: unset, or not an
    /// http(s) URL).
    fn public_origin(&self) -> Option<PublicOrigin> {
        let url = url::Url::parse(self.config.public_url.as_deref()?).ok()?;
        let (scheme, default_port) = match url.scheme() {
            "https" => ("https", 443),
            "http" => ("http", 80),
            _ => return None,
        };
        Some(PublicOrigin {
            scheme,
            default_port,
            port: url.port().unwrap_or(default_port),
        })
    }

    /// `host` (a `Host` value or URL authority) as sign-in tokens name it:
    /// lowercase, without the scheme's default port. `None` for a port that
    /// is neither that one nor the public URL's.
    fn share_authority(&self, host: &str) -> Option<String> {
        let host = host.to_ascii_lowercase();
        let Some((name, port)) = host.split_once(':') else {
            return Some(host);
        };
        if !port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let port: u16 = port.parse().ok()?;
        let origin = self.public_origin()?;
        if port == origin.default_port {
            Some(name.to_owned())
        } else {
            (port == origin.port).then(|| format!("{name}:{port}"))
        }
    }

    /// The name and the attributes of one of the relay's browser cookies. On
    /// https the name has the `__Host-` prefix: only this very host can set it.
    fn browser_cookie(&self, name: &str) -> (String, &'static str) {
        if self.public_origin().is_some_and(|o| o.scheme == "https") {
            (
                format!("__Host-{name}"),
                "Path=/; HttpOnly; SameSite=Lax; Secure",
            )
        } else {
            (name.to_owned(), "Path=/; HttpOnly; SameSite=Lax")
        }
    }

    /// The PKCE verifier of the sign-in with this `state`: derived with the
    /// relay's key (Ed25519 signatures are deterministic), so it is neither
    /// stored nor shown to the browser.
    fn pkce_verifier(&self, state: &str) -> String {
        sha256_hex(
            &self
                .key
                .sign_json(TYP_PKCE, &serde_json::json!({ "state": state })),
        )
    }

    /// The scheme share URLs use.
    pub(crate) fn share_scheme(&self, headers: &HeaderMap) -> &'static str {
        if self.config.public_url.is_some() {
            return self.public_origin().map_or("http", |o| o.scheme);
        }
        if headers
            .get("x-forwarded-proto")
            .and_then(|h| h.to_str().ok())
            == Some("https")
        {
            "https"
        } else {
            "http"
        }
    }

    /// What the share cookie of a request on the private share origin
    /// `host` (share `sid` on machine `mid`) says.
    pub(crate) fn share_cookie(
        &self,
        headers: &HeaderMap,
        mid: &str,
        sid: &str,
        host: &str,
    ) -> Cookie {
        let Some(raw) = cookie_value(headers, &self.browser_cookie(SESSION_COOKIE).0) else {
            return Cookie::Absent;
        };
        let Some(host) = self.share_authority(host) else {
            return Cookie::Invalid;
        };
        let claims = self
            .key
            .verify_json::<SessionClaims>(TYP_SESSION, raw)
            .ok()
            .filter(|c| {
                c.live()
                    && c.mid == mid
                    && c.sid == sid
                    && c.host == host
                    && c.exp.saturating_sub(c.iat) <= SESSION_TTL_SECS
            });
        match claims.map(|c| c.identity()) {
            Some(who) if self.admit(&who).is_ok() => Cookie::Valid(who),
            _ => Cookie::Invalid,
        }
    }

    /// The limits of the unauthenticated viewer path and of refused tickets.
    pub(crate) fn viewer_limits(&self) -> &crate::viewer::ViewerLimits {
        &self.share.viewer
    }

    /// Takes one anonymous request from `client` and `machine`'s buckets.
    pub(crate) fn share_rate_limit(&self, client: &str, machine: &str) -> Result<(), Duration> {
        let l = self.config.share_limits;
        let now = Instant::now();
        let mut b = self.share.buckets.lock().expect("buckets");
        b.by_ip
            .take(&ip_rate_key(client), l.per_ip_rps, l.per_ip_burst, now)?;
        b.by_machine
            .take(machine, l.per_machine_rps, l.per_machine_burst, now)
    }

    /// The redirect that sends a browser without a credential to the
    /// sign-in (`url`: the page it asked for), with the start cookie that
    /// ties the sign-in to this browser.
    pub(crate) fn share_login_redirect(&self, url: &str) -> Response {
        let base = self
            .config
            .public_url
            .as_deref()
            .unwrap_or_default()
            .trim_end_matches('/');
        let secret = crate::os_random_hex(16);
        let bind = sha256_hex(&secret);
        let mut q = url::form_urlencoded::Serializer::new(String::new());
        q.append_pair("return", url);
        q.append_pair("bind", &bind);
        let mut response = redirect(&format!("{base}/v1/web/login?{}", q.finish()));
        let (name, attrs) =
            self.browser_cookie(&format!("{START_COOKIE}{}", &bind[..COOKIE_ID_LEN]));
        add_cookie(
            &mut response,
            &format!("{name}={secret}; {attrs}; Max-Age={LOGIN_TTL_SECS}"),
        );
        response
    }

    async fn discover(&self) -> Result<&(String, String), String> {
        let oidc = self.config.oidc.as_ref().ok_or("no OIDC issuer")?;
        self.share
            .discovery
            .get_or_try_init(|| async {
                let issuer = oidc.config().issuer.trim_end_matches('/').to_owned();
                let doc: serde_json::Value = self
                    .share
                    .http
                    .get(format!("{issuer}/.well-known/openid-configuration"))
                    .send()
                    .await
                    .and_then(|r| r.error_for_status())
                    .map_err(|e| format!("OIDC discovery: {e}"))?
                    .json()
                    .await
                    .map_err(|e| format!("OIDC discovery: {e}"))?;
                let get = |k: &str| {
                    doc[k]
                        .as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| format!("OIDC discovery has no {k}"))
                };
                Ok((get("authorization_endpoint")?, get("token_endpoint")?))
            })
            .await
    }

    /// `return` must be a private share origin of this relay on a machine
    /// that exists, with the relay's own scheme and port: the sign-in never
    /// redirects anywhere else.
    fn valid_return(&self, raw: &str) -> Option<ReturnTo> {
        let url = url::Url::parse(raw).ok()?;
        if url.scheme() != self.public_origin()?.scheme
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return None;
        }
        let host = url.host_str()?;
        let authority = match url.port() {
            Some(port) => self.share_authority(&format!("{host}:{port}"))?,
            None => self.share_authority(host)?,
        };
        let (label, _) = self.share_origin(host)?;
        if label.kind != ShareKind::Private {
            return None;
        }
        let to = match url.query() {
            Some(q) => format!("{}?{q}", url.path()),
            None => url.path().to_owned(),
        };
        let to = if to.len() > MAX_RETURN_LEN {
            "/".to_owned()
        } else {
            to
        };
        Some(ReturnTo { authority, to })
    }

    /// The sign-in `state` belongs to, if this browser started it, and the
    /// name of its cookie.
    fn started_login(&self, headers: &HeaderMap, state: &str) -> Option<(LoginClaims, String)> {
        let id = state.get(..COOKIE_ID_LEN).filter(|id| is_hex(id))?;
        let (name, _) = self.browser_cookie(&format!("{LOGIN_COOKIE}{id}"));
        let claims = self
            .key
            .verify_json::<LoginClaims>(TYP_LOGIN, cookie_value(headers, &name)?)
            .ok()?;
        (live(claims.iat, claims.exp) && same_secret(&claims.state, state))
            .then_some((claims, name))
    }
}

/// `GET /v1/web/login?return=<share url>&bind=<hash>`: starts the OIDC
/// sign-in.
pub async fn login(
    State(relay): State<Relay>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !relay.share_web_enabled() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(back) = q.get("return").and_then(|r| relay.valid_return(r)) else {
        crate::auth_log::share_event("web_login_refused", "bad_return");
        return page(
            StatusCode::BAD_REQUEST,
            "This link is not a Cua share link.",
        );
    };
    // Every sign-in starts on the share origin, which leaves the start
    // cookie; one that did not goes there first.
    let Some(bind) = q.get("bind").filter(|b| is_hex_of(b, 64)) else {
        return redirect(&format!(
            "{}://{}{}",
            relay.share_scheme(&headers),
            back.authority,
            back.to
        ));
    };
    let (auth_endpoint, _) = match relay.discover().await {
        Ok(d) => d.clone(),
        Err(e) => {
            tracing::warn!(error = %e, "share sign-in: identity provider unavailable");
            crate::auth_log::share_event("web_login_failed", "idp_unavailable");
            return page(
                StatusCode::BAD_GATEWAY,
                "Sign-in is unavailable right now. Try again in a minute.",
            );
        }
    };
    let web = relay.config.share_web.as_ref().expect("enabled");
    let state = crate::os_random_hex(24);
    let redirect_uri = format!(
        "{}/v1/web/callback",
        relay
            .config
            .public_url
            .as_deref()
            .unwrap_or_default()
            .trim_end_matches('/')
    );
    let Ok(mut target) = url::Url::parse(&auth_endpoint) else {
        return page(StatusCode::BAD_GATEWAY, "Sign-in is unavailable right now.");
    };
    target
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &web.client_id)
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("scope", "openid")
        .append_pair("state", &state)
        .append_pair(
            "code_challenge",
            &pkce_challenge(&relay.pkce_verifier(&state)),
        )
        .append_pair("code_challenge_method", "S256");
    let mut response = redirect(target.as_str());
    let (prefix, attrs) = relay.browser_cookie(LOGIN_COOKIE);
    let started = cookie_names(&headers, &prefix);
    for old in &started[..(started.len() + 1).saturating_sub(MAX_LOGIN_COOKIES)] {
        add_cookie(&mut response, &format!("{old}=; {attrs}; Max-Age=0"));
    }
    let now = now_secs();
    let id = state[..COOKIE_ID_LEN].to_owned();
    let token = relay.key.sign_json(
        TYP_LOGIN,
        &LoginClaims {
            state,
            host: back.authority,
            to: back.to,
            bind: bind.clone(),
            iat: now,
            exp: now + LOGIN_TTL_SECS,
        },
    );
    add_cookie(
        &mut response,
        &format!("{prefix}{id}={token}; {attrs}; Max-Age={LOGIN_TTL_SECS}"),
    );
    response
}

/// `GET /v1/web/callback?code&state`: finishes the sign-in and sends the
/// browser back to its share origin with a one-time code. Only the browser
/// that started the sign-in can finish it.
pub async fn callback(
    State(relay): State<Relay>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !relay.share_web_enabled() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some((login, cookie)) = q
        .get("state")
        .and_then(|s| relay.started_login(&headers, s))
    else {
        crate::auth_log::share_event("web_login_failed", "unknown_state");
        return page(
            StatusCode::BAD_REQUEST,
            "This sign-in expired. Open the link again.",
        );
    };
    let mut response = finish_login(&relay, &q, &login).await;
    let (_, attrs) = relay.browser_cookie(LOGIN_COOKIE);
    add_cookie(&mut response, &format!("{cookie}=; {attrs}; Max-Age=0"));
    response
}

async fn finish_login(relay: &Relay, q: &HashMap<String, String>, login: &LoginClaims) -> Response {
    if q.contains_key("error") {
        crate::auth_log::share_event("web_login_failed", "idp_error");
        return page(StatusCode::FORBIDDEN, "Sign-in was cancelled or refused.");
    }
    let Some(code) = q.get("code") else {
        crate::auth_log::share_event("web_login_failed", "no_code");
        return page(
            StatusCode::BAD_REQUEST,
            "Sign-in did not finish. Open the link again.",
        );
    };
    let identity = match exchange(relay, code, &relay.pkce_verifier(&login.state)).await {
        Ok(i) => i,
        Err(reason) => {
            crate::auth_log::share_event("web_login_failed", reason);
            return page(
                StatusCode::FORBIDDEN,
                "Sign-in did not work. Open the link again.",
            );
        }
    };
    let Some((label, mid)) = relay.share_origin(&login.host) else {
        crate::auth_log::share_event("web_login_failed", "share_gone");
        return page(StatusCode::NOT_FOUND, "This link is no longer available.");
    };
    let mut claims = SessionClaims::new(&identity, &mid, &label.sid, &login.host, CODE_TTL_SECS);
    claims.bind = Some(login.bind.clone());
    let token = relay.key.sign_json(TYP_CODE, &claims);
    let mut q = url::form_urlencoded::Serializer::new(String::new());
    q.append_pair("code", &token);
    q.append_pair("to", &login.to);
    crate::auth_log::share_event("web_login_ok", "code_issued");
    redirect(&format!(
        "{}://{}{SESSION_PATH}?{}",
        relay.share_scheme(&HeaderMap::new()),
        login.host,
        q.finish()
    ))
}

async fn exchange(relay: &Relay, code: &str, verifier: &str) -> Result<Identity, &'static str> {
    let (_, token_endpoint) = relay.discover().await.map_err(|_| "idp_unavailable")?;
    let web = relay.config.share_web.as_ref().ok_or("disabled")?;
    let redirect_uri = format!(
        "{}/v1/web/callback",
        relay
            .config
            .public_url
            .as_deref()
            .unwrap_or_default()
            .trim_end_matches('/')
    );
    let mut form = vec![
        ("grant_type", "authorization_code".to_owned()),
        ("code", code.to_owned()),
        ("redirect_uri", redirect_uri),
        ("client_id", web.client_id.clone()),
        ("code_verifier", verifier.to_owned()),
    ];
    if let Some(secret) = &web.client_secret {
        form.push(("client_secret", secret.clone()));
    }
    let response = relay
        .share
        .http
        .post(token_endpoint)
        .form(&form)
        .send()
        .await
        .map_err(|_| "token_endpoint_unreachable")?;
    if !response.status().is_success() {
        return Err("token_endpoint_refused");
    }
    let body: serde_json::Value = response
        .json()
        .await
        .map_err(|_| "token_endpoint_invalid")?;
    let access = body["access_token"].as_str().ok_or("no_access_token")?;
    let oidc = relay.config.oidc.as_ref().ok_or("disabled")?;
    relay
        .account_for_token(oidc, access)
        .await
        .map_err(|_| "token_invalid")
}

/// `GET /_cua/session?code&to` on a private share origin: trades the
/// login code for the session cookie, for the browser that started the
/// sign-in.
pub fn session(relay: &Relay, request: &Request) -> Response {
    let headers = request.headers();
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    let fail = |why: &'static str| {
        crate::auth_log::share_event("web_session_refused", why);
        page(
            StatusCode::FORBIDDEN,
            "This sign-in link did not work. Open the share link again.",
        )
    };
    if request.method() != axum::http::Method::GET {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let Some(host) = relay.share_authority(host) else {
        return fail("foreign_port");
    };
    let Some((label, mid)) = relay
        .share_origin(&host)
        .filter(|(l, _)| l.kind == ShareKind::Private)
    else {
        return fail("not_a_share_origin");
    };
    let query: HashMap<String, String> =
        url::form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes())
            .into_owned()
            .collect();
    let Some(code) = query.get("code") else {
        return fail("no_code");
    };
    let claims = match relay.key.verify_json::<SessionClaims>(TYP_CODE, code) {
        Ok(c) if c.live() && c.mid == mid && c.sid == label.sid && c.host == host => c,
        _ => return fail("bad_code"),
    };
    let bind = claims.bind.as_deref().unwrap_or_default();
    let (start_cookie, attrs) = relay.browser_cookie(&format!(
        "{START_COOKIE}{}",
        bind.get(..COOKIE_ID_LEN).unwrap_or_default()
    ));
    if !cookie_value(headers, &start_cookie).is_some_and(|s| same_secret(&sha256_hex(s), bind)) {
        return fail("other_browser");
    }
    let who = claims.identity();
    if relay.admit(&who).is_err() {
        return fail("account_erased");
    }
    {
        let mut used = relay.share.used_codes.lock().expect("used codes");
        let now = now_secs();
        used.retain(|_, exp| *exp > now);
        if used.insert(claims.jti.clone(), claims.exp).is_some() {
            return fail("code_reused");
        }
    }
    let session = SessionClaims::new(&who, &mid, &label.sid, &host, SESSION_TTL_SECS);
    let token = relay.key.sign_json(TYP_SESSION, &session);
    let to = query
        .get("to")
        .map(String::as_str)
        .filter(|t| same_path_ok(t))
        .unwrap_or("/");
    let mut response = redirect(to);
    let (name, _) = relay.browser_cookie(SESSION_COOKIE);
    add_cookie(
        &mut response,
        &format!("{name}={token}; {attrs}; Max-Age={SESSION_TTL_SECS}"),
    );
    add_cookie(
        &mut response,
        &format!("{start_cookie}=; {attrs}; Max-Age=0"),
    );
    crate::auth_log::share_event("web_session_issued", "cookie_set");
    response
}

/// The routes of the browser sign-in (on the relay's own origin).
pub fn routes() -> axum::Router<Relay> {
    axum::Router::new()
        .route("/v1/web/login", axum::routing::get(login))
        .route("/v1/web/callback", axum::routing::get(callback))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MACHINE: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn labels_parse_and_map_to_machine_paths() {
        let private = format!("s{}-{}", "a".repeat(16), &MACHINE[..12]);
        let l = parse_label(&private).unwrap();
        assert_eq!(l.kind, ShareKind::Private);
        assert_eq!(l.machine_label, &MACHINE[..12]);
        assert_eq!(
            machine_path(&l, "/app/x", Some("q=1")),
            format!("/share/{}/app/x?q=1", "a".repeat(16))
        );
        assert_eq!(
            machine_path(&l, "", None),
            format!("/share/{}/", "a".repeat(16))
        );
        let public = format!("p{}-{}", "b".repeat(40), &MACHINE[..16]);
        let l = parse_label(&public).unwrap();
        assert_eq!(l.kind, ShareKind::Public);
        assert_eq!(
            machine_path(&l, "/", None),
            format!("/share/pub/{}/", "b".repeat(40))
        );
        // Wrong lengths, kinds, characters, too-short machine labels, and
        // labels past the DNS limit are not share labels.
        for bad in [
            format!("s{}-{}", "a".repeat(15), &MACHINE[..12]),
            format!("p{}-{}", "a".repeat(16), &MACHINE[..12]),
            format!("x{}-{}", "a".repeat(16), &MACHINE[..12]),
            format!("s{}-{}", "A".repeat(16), &MACHINE[..12]),
            format!("s{}-{}", "a".repeat(16), &MACHINE[..11]),
            format!("p{}-{}", "b".repeat(40), MACHINE),
            "machine-0001".to_owned(),
        ] {
            assert!(parse_label(&bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn machine_labels_are_the_hex_start_of_an_id() {
        assert_eq!(derived_label(MACHINE).as_deref(), Some(&MACHINE[..16]));
        assert_eq!(
            derived_label(&MACHINE[..12]).as_deref(),
            Some(&MACHINE[..12])
        );
        for none in [&MACHINE[..11], "space-0123456789abcdef", "0123456789ab-mac"] {
            assert_eq!(derived_label(none), None, "{none}");
        }
        assert!(!is_machine_label(MACHINE), "too long for a public share");
    }

    #[test]
    fn paths_name_their_share() {
        assert_eq!(
            share_of_path("/share/pub/tok/x"),
            Some((ShareKind::Public, "tok".into()))
        );
        assert_eq!(
            share_of_path("/share/abc/x"),
            Some((ShareKind::Private, "abc".into()))
        );
        assert_eq!(share_of_path("/sharex/abc"), None);
        assert_eq!(share_of_path("/viewer/x"), None);
    }

    #[test]
    fn token_buckets_refill_and_refuse() {
        let mut table = BucketTable::default();
        let t0 = Instant::now();
        for _ in 0..3 {
            table.take("ip", 1.0, 3.0, t0).unwrap();
        }
        let wait = table.take("ip", 1.0, 3.0, t0).unwrap_err();
        assert!(wait >= Duration::from_millis(900), "{wait:?}");
        // Another key has its own bucket; time refills.
        table.take("other", 1.0, 3.0, t0).unwrap();
        table
            .take("ip", 1.0, 3.0, t0 + Duration::from_secs(2))
            .unwrap();
    }

    #[test]
    fn the_bucket_table_is_bounded_and_keeps_buckets_in_use() {
        let mut table = BucketTable::default();
        let t0 = Instant::now();
        table.take("busy", 0.001, 1.0, t0).unwrap();
        for i in 0..MAX_BUCKETS * 3 {
            table.take(&format!("k{i}"), 1.0, 3.0, t0).unwrap();
            assert!(table.current.len() + table.previous.len() <= MAX_BUCKETS);
            if i % 1000 == 0 {
                assert!(table.take("busy", 0.001, 1.0, t0).is_err(), "{i}");
            }
        }
    }

    #[test]
    fn clients_are_limited_per_ipv4_address_and_ipv6_64() {
        for (client, key) in [
            ("203.0.113.7", "203.0.113.7"),
            ("::ffff:203.0.113.7", "203.0.113.7"),
            ("2001:db8:1:2::1", "2001:db8:1:2::/64"),
            ("2001:db8:1:2:ffff:ffff:ffff:ffff", "2001:db8:1:2::/64"),
            ("2001:db8:1:3::1", "2001:db8:1:3::/64"),
            ("::1", "::/64"),
            ("unknown", "unknown"),
        ] {
            assert_eq!(ip_rate_key(client), key, "{client}");
        }
    }

    fn relay_at(public_url: Option<&str>) -> Relay {
        Relay::new(crate::server::RelayConfig {
            host_domain: Some("relay.test".into()),
            public_url: public_url.map(str::to_owned),
            ..Default::default()
        })
    }

    #[test]
    fn share_authorities_are_on_the_relays_own_ports() {
        let ok = |public: Option<&str>, host: &str| relay_at(public).share_authority(host);
        let https = Some("https://relay.test");
        assert_eq!(ok(https, "S.relay.test").as_deref(), Some("s.relay.test"));
        assert_eq!(
            ok(https, "s.relay.test:443").as_deref(),
            Some("s.relay.test")
        );
        for port in ["80", "8443", "25565", "", "+443", "443:1", "65979"] {
            assert_eq!(ok(https, &format!("s.relay.test:{port}")), None, "{port}");
        }
        let other = Some("HTTPS://relay.test:8443/");
        assert_eq!(
            ok(other, "s.relay.test:8443").as_deref(),
            Some("s.relay.test:8443")
        );
        assert_eq!(
            ok(other, "s.relay.test:443").as_deref(),
            Some("s.relay.test")
        );
        assert_eq!(ok(other, "s.relay.test:8444"), None);
        assert_eq!(
            relay_at(other).browser_cookie("x"),
            ("__Host-x".into(), "Path=/; HttpOnly; SameSite=Lax; Secure")
        );
        assert_eq!(ok(None, "s.relay.test").as_deref(), Some("s.relay.test"));
        assert_eq!(ok(None, "s.relay.test:80"), None);
    }

    #[test]
    fn started_logins_need_the_signed_live_cookie_of_their_state() {
        let relay = relay_at(Some("https://relay.test"));
        let state = "ab".repeat(24);
        let claims = |state: &str, iat: u64, exp: u64| LoginClaims {
            state: state.to_owned(),
            host: "s.relay.test".into(),
            to: "/".into(),
            bind: "0".repeat(64),
            iat,
            exp,
        };
        let now = now_secs();
        let found = |name: &str, token: &str, state: &str| {
            let mut h = HeaderMap::new();
            h.insert(
                header::COOKIE,
                HeaderValue::from_str(&format!("{name}={token}")).unwrap(),
            );
            relay.started_login(&h, state).is_some()
        };
        let name = "__Host-cua_share_login_abababab";
        let good = relay
            .key
            .sign_json(TYP_LOGIN, &claims(&state, now, now + 60));
        assert!(found(name, &good, &state));
        // Another state with the same start, or none; a cookie a sibling
        // host could have set.
        let near = format!("{}cd", &state[..46]);
        for other in [
            near.as_str(),
            "abababab",
            "",
            "nope",
            "\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}",
        ] {
            assert!(!found(name, &good, other), "{other}");
        }
        assert!(!found("cua_share_login_abababab", &good, &state));
        // Expired, of another type, signed with another key.
        for bad in [
            relay
                .key
                .sign_json(TYP_LOGIN, &claims(&state, now - 700, now - 100)),
            relay
                .key
                .sign_json(TYP_CODE, &claims(&state, now, now + 60)),
            crate::assertion::RelayKey::generate()
                .sign_json(TYP_LOGIN, &claims(&state, now, now + 60)),
        ] {
            assert!(!found(name, &bad, &state));
        }
        // The verifier is stable for a state, and only for it.
        assert_eq!(relay.pkce_verifier(&state), relay.pkce_verifier(&state));
        assert_ne!(relay.pkce_verifier(&state), relay.pkce_verifier(&near));
    }

    #[test]
    fn cookies_are_stripped_and_app_cookies_confined() {
        let mut h = HeaderMap::new();
        h.append(
            header::COOKIE,
            HeaderValue::from_str(&format!(
                "a=1; {SESSION_COOKIE}=tok; __Host-{SESSION_COOKIE}=tok; \
                 __Host-{START_COOKIE}01234567=secret; b=2"
            ))
            .unwrap(),
        );
        strip_session_cookie(&mut h);
        assert_eq!(h.get(header::COOKIE).unwrap(), "a=1; b=2");
        let mut only = HeaderMap::new();
        only.append(
            header::COOKIE,
            HeaderValue::from_str(&format!("{SESSION_COOKIE}=tok")).unwrap(),
        );
        strip_session_cookie(&mut only);
        assert!(only.get(header::COOKIE).is_none());

        let mut r = HeaderMap::new();
        for c in [
            "sid=1; Domain=relay.example; Path=/; HttpOnly",
            "cua_share_session=evil; Path=/",
            "CUA_SHARE_SESSION=; Max-Age=0",
            "__Host-cua_share_session=evil; Path=/; Secure",
            "__Host-cua_share_start_01234567=evil; Path=/; Secure",
            "k=v; domain=.example.com; Secure",
        ] {
            r.append(header::SET_COOKIE, HeaderValue::from_str(c).unwrap());
        }
        sanitize_set_cookies(&mut r);
        let kept: Vec<_> = r
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap().to_owned())
            .collect();
        assert_eq!(kept, ["sid=1; Path=/; HttpOnly", "k=v; Secure"]);
    }

    #[test]
    fn return_paths_stay_on_the_origin() {
        assert!(same_path_ok("/a/b?c=1"));
        assert!(!same_path_ok("//evil.example/"));
        assert!(!same_path_ok("https://evil.example/"));
        assert!(!same_path_ok("/\\evil.example"));
        assert!(!same_path_ok("/a\r\nSet-Cookie: x=1"));
    }

    #[test]
    fn pkce_matches_the_rfc_example() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    fn cookie_headers(token: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            HeaderValue::from_str(&format!("x=1; {SESSION_COOKIE}={token}")).unwrap(),
        );
        h
    }

    #[tokio::test]
    async fn cookies_are_checked_for_machine_share_host_and_expiry() {
        let relay = Relay::new(crate::server::RelayConfig {
            host_domain: Some("relay.test".into()),
            ..Default::default()
        });
        let who = Identity {
            user: "ada".into(),
            account: "ada".into(),
            email: Some("ada@example.com".into()),
            name: None,
            auth_time: None,
            issued_at: Some(1_700_000_000),
            mfa: false,
            azp: None,
            orgs: vec![OrgClaim {
                alias: "acme".into(),
                id: Some("o1".into()),
                role: "admin",
            }],
        };
        let checks = async {
            let host = "sabc-0123456789ab.relay.test";
            let good = SessionClaims::new(&who, "machine-1", "sid1", host, 60);
            let token = relay.key.sign_json(TYP_SESSION, &good);
            let check = |token: &str, mid: &str, sid: &str, host: &str| {
                relay.share_cookie(&cookie_headers(token), mid, sid, host)
            };
            // Valid for exactly this machine, share and host, and the identity
            // (organizations included) round-trips.
            match check(&token, "machine-1", "sid1", &host.to_uppercase()) {
                Cookie::Valid(i) => assert_eq!(i, who),
                other => panic!("{other:?}"),
            }
            for (mid, sid, host) in [
                ("machine-2", "sid1", host),
                ("machine-1", "sid2", host),
                ("machine-1", "sid1", "sdef-0123456789ab.relay.test"),
            ] {
                assert!(
                    matches!(check(&token, mid, sid, host), Cookie::Invalid),
                    "{mid} {sid} {host}"
                );
            }
            // Expired, from the future, longer than 12 hours, another type
            // (a login code), another key.
            let mut old = SessionClaims::new(&who, "machine-1", "sid1", host, 60);
            old.iat -= 600;
            old.exp -= 600;
            let mut future = SessionClaims::new(&who, "machine-1", "sid1", host, 60);
            future.iat += 3600;
            future.exp += 3600;
            let long = SessionClaims::new(&who, "machine-1", "sid1", host, SESSION_TTL_SECS + 3600);
            for bad in [
                relay.key.sign_json(TYP_SESSION, &old),
                relay.key.sign_json(TYP_SESSION, &future),
                relay.key.sign_json(TYP_SESSION, &long),
                relay.key.sign_json(TYP_CODE, &good),
                crate::assertion::RelayKey::generate().sign_json(TYP_SESSION, &good),
                "garbage".to_owned(),
            ] {
                assert!(matches!(
                    check(&bad, "machine-1", "sid1", host),
                    Cookie::Invalid
                ));
            }
            assert!(matches!(
                relay.share_cookie(&HeaderMap::new(), "machine-1", "sid1", host),
                Cookie::Absent
            ));
            // The account was erased: a sign-in from before it is no good,
            // however new the session made from it, nor one that does not say
            // when it was.
            relay.grants.erase_account("ada", &[]).await.unwrap();
            let at = |issued_at: Option<u64>| {
                let who = Identity {
                    issued_at,
                    ..who.clone()
                };
                let c = SessionClaims::new(&who, "machine-1", "sid1", host, 60);
                let token = relay.key.sign_json(TYP_SESSION, &c);
                matches!(check(&token, "machine-1", "sid1", host), Cookie::Valid(_))
            };
            assert!(!at(who.issued_at));
            assert!(!at(None));
            assert!(at(Some(now_secs() + 1)), "signed up again");
        };
        relay.erasures.run(checks).await.unwrap();
    }
}
