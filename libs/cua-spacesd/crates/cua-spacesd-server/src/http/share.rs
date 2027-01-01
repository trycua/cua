// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `/share/*`: the host's `cua share` links.
//!
//! The cua daemon owns the share records and serves the shared ports and
//! files on a Unix socket (the share gateway). This route reverse-proxies
//! to it, so the relay (or a direct connection) is the only way in and the
//! gateway never listens on a network address.
//!
//! - `/share/<id>/…` (private or team share): the caller must be a relay
//!   account verified by this machine (the relay's signed assertion), or
//!   hold the machine's env token (the owner, directly). The verified
//!   caller travels to the gateway as JSON in [`CALLER_HEADER`]; any value
//!   the client sent is dropped first, so the gateway can trust it. The
//!   gateway decides who may open which share (owner, team).
//! - `/share/pub/<token>/…` (public share): no credential. The token is the
//!   credential; the gateway checks it, its expiry and its revocation, and
//!   rate-limits it. No caller header is sent.
//!
//! Without `shares` in the host policy (or a gateway socket) every
//! `/share/*` answers 404, and a machine that stopped sharing answers 403.
//! The route is an extension: it is not part of the env spec's path list.
//!
//! Credentials of the client (`authorization`, the relay assertion, the env
//! token header, the caller header) are removed before the request goes to
//! the gateway, which forwards it to apps that must never see them.
//! WebSocket upgrades are spliced through. Request and response bodies
//! stream.

#[cfg(unix)]
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, StatusCode};
#[cfg(unix)]
use axum::http::{HeaderName, HeaderValue};
use axum::response::{IntoResponse, Response};
use serde::Serialize;

use crate::context::ServerContext;

/// The route prefix.
pub const SHARE_PATH: &str = "/share";
/// Prefix of public (token) shares.
pub const PUBLIC_PREFIX: &str = "/share/pub/";
/// The verified caller, as ASCII-only JSON, for the gateway.
pub const CALLER_HEADER: &str = "x-cua-share-caller";

/// The verified caller the gateway receives.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct ShareCaller {
    /// Account id.
    pub account: String,
    /// Verified email, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// Display name, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `owner`, `shared` or `viewer`.
    pub role: String,
    /// Teams the relay admitted the account through.
    pub teams: Vec<String>,
    /// `relay` (relay assertion) or `token` (the env token, directly).
    pub via: &'static str,
}

/// Headers of the client that never reach the gateway.
#[cfg(unix)]
const STRIP: &[&str] = &[
    CALLER_HEADER,
    "authorization",
    "x-cua-env-authorization",
    "x-cua-relay-assertion",
    "x-cua-relay-authorization",
    "x-cua-device-session",
    "x-cua-principal-bin",
    "proxy-authorization",
];

#[cfg(unix)]
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-connection",
    "proxy-authenticate",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// The share a request path names, for logs: `/share/<id>`, or a public
/// token cut to its first six characters. Never the rest of the path, which
/// is the caller's to choose.
fn label(path: &str) -> String {
    let first = |rest: &str| rest.split('/').next().unwrap_or_default().to_owned();
    match path.strip_prefix(PUBLIC_PREFIX) {
        Some(rest) => {
            let head: String = first(rest).chars().take(6).collect();
            format!("{PUBLIC_PREFIX}{head}…")
        }
        None => {
            let rest = path.strip_prefix(SHARE_PATH).unwrap_or_default();
            format!("{SHARE_PATH}/{}", first(rest.trim_start_matches('/')))
        }
    }
}

/// One request's line in the access log, written when this is dropped: a
/// caller that hangs up before the answer is still recorded.
///
/// The log is short and drops its oldest lines, and it folds repeated lines
/// into one. So it names a share only once the gateway knew it: anybody can
/// make up links, and a new line for each would push everyone else's out.
struct Access {
    ctx: ServerContext,
    via: &'static str,
    who: String,
    what: String,
}

impl Access {
    fn new(ctx: &ServerContext, caller: Option<&ShareCaller>) -> Self {
        let (via, who) = caller.map_or(("public", "anonymous"), |c| (c.via, &c.account));
        Self {
            ctx: ctx.clone(),
            via,
            who: who.to_owned(),
            what: "share (no answer)".into(),
        }
    }

    fn answered(&mut self, path: &str, status: StatusCode) {
        self.what = match status {
            // What the gateway says of a link it does not know, and what this
            // machine says when it could not ask.
            StatusCode::NOT_FOUND
            | StatusCode::TOO_MANY_REQUESTS
            | StatusCode::NOT_IMPLEMENTED
            | StatusCode::BAD_GATEWAY => "share (not opened)".into(),
            _ => format!("share {}", label(path)),
        };
    }
}

impl Drop for Access {
    fn drop(&mut self) {
        self.ctx
            .auth()
            .record_access(self.via, &self.who, &self.what);
    }
}

/// `headers` as the caller's credentials on this route. An app opened through
/// its link posts to itself and opens WebSockets with this host's origin,
/// which identifies nobody elsewhere on this server (see `crate::tailnet`);
/// here it only reaches a share whose id the page already has.
fn credentials(headers: &HeaderMap) -> HeaderMap {
    let mut headers = headers.clone();
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let own = match (origins.next().map(|v| v.to_str()), origins.next(), host) {
        (Some(Ok(origin)), None, Some(host)) => origin
            .split_once("://")
            .is_some_and(|(_, authority)| authority.eq_ignore_ascii_case(host)),
        _ => false,
    };
    if own {
        headers.remove(header::ORIGIN);
    }
    headers
}

fn refuse(status: StatusCode, message: &'static str) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], message).into_response()
}

/// `value` as JSON in printable ASCII only: every other character becomes a
/// `\uXXXX` escape (a surrogate pair above U+FFFF), which any JSON parser
/// reads back as the same text. In compact JSON such characters occur only
/// inside strings, so escaping them never touches the structure.
#[cfg(unix)]
fn ascii_json(value: &impl Serialize) -> serde_json::Result<String> {
    let json = serde_json::to_string(value)?;
    let mut out = String::with_capacity(json.len());
    let mut units = [0u16; 2];
    for c in json.chars() {
        if matches!(c, ' '..='~') {
            out.push(c);
        } else {
            for unit in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    Ok(out)
}

/// The [`CALLER_HEADER`] value for `caller`. A caller that cannot be written
/// is an error of this machine: sent on without the header, the gateway would
/// take a signed-in account for an anonymous one.
#[cfg(unix)]
#[allow(clippy::result_large_err)]
fn caller_header(caller: &impl Serialize) -> Result<HeaderValue, Response> {
    ascii_json(caller)
        .ok()
        .and_then(|json| HeaderValue::from_str(&json).ok())
        .ok_or_else(|| {
            tracing::error!("could not write the verified share caller as a header");
            refuse(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not pass your account to the share gateway",
            )
        })
}

/// `ANY /share` and `/share/{*rest}`.
pub async fn handle(State(ctx): State<ServerContext>, request: Request) -> Response {
    let path = request.uri().path().to_owned();
    // From before the caller is checked, so no revocation is missed.
    let revoked = ctx.connection_revocations();
    let gateway = match ctx.auth().share_gateway() {
        Ok(Some(socket)) => socket,
        Ok(None) => return refuse(StatusCode::NOT_FOUND, "not found"),
        Err(_) => return refuse(StatusCode::FORBIDDEN, "this machine stopped sharing"),
    };
    let headers = request.headers();
    let caller = if path.starts_with(PUBLIC_PREFIX) {
        None
    } else {
        match caller_of(&ctx, &credentials(headers)) {
            Ok(caller) => Some(caller),
            Err(response) => return response,
        }
    };
    let mut access = Access::new(&ctx, caller.as_ref());
    let response = proxy(gateway, request, caller, revoked).await;
    access.answered(&path, response.status());
    response
}

#[allow(clippy::result_large_err)]
fn caller_of(ctx: &ServerContext, headers: &HeaderMap) -> Result<ShareCaller, Response> {
    match ctx.auth().authenticate_external(headers) {
        Some(Ok(grant)) => {
            let Some(account) = grant.account else {
                return Err(refuse(StatusCode::FORBIDDEN, "no account on this call"));
            };
            // Neither reaches a plain HTTP route, whatever its account opens
            // from a computer.
            if account.phone.is_some() || account.space.is_some() {
                return Err(refuse(
                    StatusCode::FORBIDDEN,
                    "this link cannot be opened from a phone or with access to one Space's thread",
                ));
            }
            Ok(ShareCaller {
                account: account.account,
                email: account.email,
                name: account.name,
                role: if grant.view_only {
                    "viewer".into()
                } else {
                    account.role
                },
                teams: account.teams,
                via: "relay",
            })
        }
        Some(Err(_)) => Err(refuse(StatusCode::FORBIDDEN, "not allowed on this machine")),
        None => {
            // The env token, presented directly: the machine's owner.
            if ctx.auth().has_token() && ctx.auth().check_headers(headers) {
                Ok(ShareCaller {
                    account: "token".into(),
                    email: None,
                    name: None,
                    role: "owner".into(),
                    teams: Vec::new(),
                    via: "token",
                })
            } else {
                Err(refuse(
                    StatusCode::UNAUTHORIZED,
                    "sign in to open this link",
                ))
            }
        }
    }
}

#[cfg(unix)]
async fn proxy(
    socket: std::path::PathBuf,
    request: Request,
    caller: Option<ShareCaller>,
    mut revoked: tokio::sync::watch::Receiver<u64>,
) -> Response {
    use hyper_util::rt::TokioIo;

    let mut request = request;
    let upgrade = request
        .headers()
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let client_upgrade = upgrade.then(|| hyper::upgrade::on(&mut request));
    let (parts, body) = request.into_parts();

    let mut headers = parts.headers.clone();
    for name in STRIP {
        headers.remove(*name);
    }
    for name in HOP_BY_HOP {
        headers.remove(*name);
    }
    if upgrade {
        headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        // The WebSocket handshake headers survive (they are not hop-by-hop).
        for name in [
            "sec-websocket-key",
            "sec-websocket-version",
            "sec-websocket-protocol",
            "sec-websocket-extensions",
        ] {
            if let Some(v) = parts.headers.get(name) {
                headers.insert(HeaderName::from_static(name), v.clone());
            }
        }
    }
    if let Some(caller) = &caller {
        match caller_header(caller) {
            Ok(v) => headers.insert(HeaderName::from_static(CALLER_HEADER), v),
            Err(response) => return response,
        };
    }
    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|p| p.as_str().to_owned())
        .unwrap_or_else(|| "/".into());
    let mut upstream = hyper::Request::builder()
        .method(parts.method.clone())
        .uri(path_and_query)
        .version(http::Version::HTTP_11);
    *upstream.headers_mut().expect("builder") = headers;
    let upstream = match upstream.body(body) {
        Ok(r) => r,
        Err(_) => return refuse(StatusCode::BAD_REQUEST, "bad request"),
    };

    let stream = match tokio::net::UnixStream::connect(&socket).await {
        Ok(s) => s,
        Err(_) => {
            return refuse(
                StatusCode::BAD_GATEWAY,
                "the share gateway is not running (cua daemon)",
            )
        }
    };
    let (mut sender, connection) =
        match hyper::client::conn::http1::handshake::<_, Body>(TokioIo::new(stream)).await {
            Ok(pair) => pair,
            Err(_) => return refuse(StatusCode::BAD_GATEWAY, "the share gateway did not answer"),
        };
    tokio::spawn(async move {
        let _ = connection.with_upgrades().await;
    });
    let mut response = match sender.send_request(upstream).await {
        Ok(r) => r,
        Err(_) => return refuse(StatusCode::BAD_GATEWAY, "the share gateway did not answer"),
    };

    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        let Some(client_upgrade) = client_upgrade else {
            return refuse(StatusCode::BAD_GATEWAY, "unexpected protocol switch");
        };
        let gateway_upgrade = hyper::upgrade::on(&mut response);
        let splice = async move {
            if let (Ok(client), Ok(gateway)) = (client_upgrade.await, gateway_upgrade.await) {
                let mut client = TokioIo::new(client);
                let mut gateway = TokioIo::new(gateway);
                let _ = tokio::io::copy_bidirectional(&mut client, &mut gateway).await;
            }
        };
        // An upgraded connection is no longer the server's to drop when the
        // access that opened it is revoked.
        tokio::spawn(async move {
            tokio::select! {
                () = splice => {}
                _ = revoked.changed() => {}
            }
        });
        let (head, _) = response.into_parts();
        return Response::from_parts(head, Body::empty());
    }

    let (mut head, body) = response.into_parts();
    for name in HOP_BY_HOP {
        head.headers.remove(*name);
    }
    // Responses are never cached by a shared proxy on the way back.
    head.headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    Response::from_parts(head, Body::new(body))
}

#[cfg(not(unix))]
async fn proxy(
    _: std::path::PathBuf,
    _: Request,
    _: Option<ShareCaller>,
    _: tokio::sync::watch::Receiver<u64>,
) -> Response {
    refuse(
        StatusCode::NOT_IMPLEMENTED,
        "shares need a Unix socket gateway; not available on this OS",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logs_name_the_share_and_nothing_else() {
        for (path, name) in [
            ("/share/pub/abcdef0123456789/x/y", "/share/pub/abcdef…"),
            ("/share/pub/ab", "/share/pub/ab…"),
            ("/share/0123456789abcdef/", "/share/0123456789abcdef"),
            ("/share/0123456789abcdef/x/y", "/share/0123456789abcdef"),
            ("/share", "/share/"),
        ] {
            assert_eq!(label(path), name);
        }
    }

    /// A phone and a thread grant reach their short lists of calls and no
    /// plain HTTP route, whatever their account opens from a computer.
    #[test]
    fn a_phone_and_a_thread_grant_open_no_share() {
        use crate::auth::{ExternalAuthenticator, ExternalGrant, PhoneCaller, RelayCaller};
        struct As(RelayCaller);
        impl ExternalAuthenticator for As {
            fn authenticate(&self, _: &HeaderMap) -> Option<Result<ExternalGrant, String>> {
                Some(Ok(ExternalGrant {
                    host_only: true,
                    account: Some(self.0.clone()),
                    ..ExternalGrant::full(Default::default())
                }))
            }
        }
        let ctx = ServerContext::new(crate::config::ServerConfig::default(), None);
        let opened = |account: RelayCaller| {
            ctx.auth().set_external(std::sync::Arc::new(As(account)));
            caller_of(&ctx, &HeaderMap::new()).map_err(|r| r.status())
        };
        let computer = RelayCaller {
            account: "ada".into(),
            role: "owner".into(),
            teams: vec!["t1".into()],
            ..Default::default()
        };
        assert_eq!(opened(computer.clone()).unwrap().role, "owner");
        let phone = RelayCaller {
            phone: Some(PhoneCaller {
                device: "dev_1".into(),
            }),
            ..computer.clone()
        };
        assert_eq!(opened(phone).unwrap_err(), StatusCode::FORBIDDEN);
        let guest = RelayCaller {
            role: "shared".into(),
            space: Some("space-1".into()),
            ..computer
        };
        assert_eq!(opened(guest).unwrap_err(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn only_the_hosts_own_origin_is_set_aside() {
        let kept = |host: &str, origins: &[&str]| {
            let mut h = HeaderMap::new();
            h.insert(header::HOST, host.parse().unwrap());
            for origin in origins {
                h.append(header::ORIGIN, origin.parse().unwrap());
            }
            credentials(&h).contains_key(header::ORIGIN)
        };
        assert!(!kept("mini:3211", &["http://mini:3211"]));
        assert!(!kept("mini:3211", &["http://MINI:3211"]));
        for other in [
            "https://evil.example",
            "http://mini:80",
            "http://mini",
            "null",
        ] {
            assert!(kept("mini:3211", &[other]), "{other}");
        }
        assert!(kept("mini:3211", &["http://mini:3211", "null"]));
    }

    #[cfg(unix)]
    fn named(name: &str) -> ShareCaller {
        ShareCaller {
            account: "ada".into(),
            email: None,
            name: Some(name.into()),
            role: "owner".into(),
            teams: vec!["t1".into()],
            via: "relay",
        }
    }

    #[cfg(unix)]
    #[test]
    fn any_name_becomes_a_printable_ascii_header() {
        for (name, wire) in [
            ("Ada \"A\" \\ Byron", r#"Ada \"A\" \\ Byron"#),
            ("Zo\u{eb}", r"Zo\u00eb"),
            ("Fran\u{e7}ois", r"Fran\u00e7ois"),
            ("\u{7530}\u{4e2d}", r"\u7530\u4e2d"),
            // Above U+FFFF: an emoji and a CJK extension B character.
            ("\u{1f980}\u{20bb7}", r"\ud83e\udd80\ud842\udfb7"),
            // The edges of one and two UTF-16 units.
            (
                "\u{ffff}\u{10000}\u{10ffff}",
                r"\uffff\ud800\udc00\udbff\udfff",
            ),
            // JSON leaves DEL and the C1 controls alone; a header may not.
            (
                "\0\t\r\n\u{1f}\u{7f}\u{80}",
                r"\u0000\t\r\n\u001f\u007f\u0080",
            ),
        ] {
            let caller = named(name);
            let value = caller_header(&caller).expect("a header");
            // `to_str` is how the gateway reads it.
            let text = value.to_str().expect("visible ASCII");
            assert_eq!(
                text,
                format!(
                    r#"{{"account":"ada","name":"{wire}","role":"owner","teams":["t1"],"via":"relay"}}"#
                )
            );
            assert!(text.bytes().all(|b| (0x20..0x7f).contains(&b)), "{text}");
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(text).unwrap(),
                serde_json::to_value(&caller).unwrap()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn every_field_is_escaped() {
        let caller = ShareCaller {
            account: "\u{e9}1".into(),
            email: Some("zo\u{eb}@example.com".into()),
            name: None,
            role: "shared".into(),
            teams: vec!["\u{7530}".into()],
            via: "relay",
        };
        assert_eq!(
            caller_header(&caller).unwrap(),
            r#"{"account":"\u00e91","email":"zo\u00eb@example.com","role":"shared","teams":["\u7530"],"via":"relay"}"#
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_caller_that_cannot_be_written_is_an_error() {
        struct Unwritable;
        impl Serialize for Unwritable {
            fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("unwritable"))
            }
        }
        let response = caller_header(&Unwritable).unwrap_err();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
