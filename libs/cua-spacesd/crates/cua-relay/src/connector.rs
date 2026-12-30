// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The chats a person connected to Cua Live (ChatGPT, Claude.ai), which Cua's
//! remote gateway speaks for.
//!
//! The gateway swaps the person's sign-in for a short account token of its own
//! (`azp` [`CONNECTOR_PARTY`], [`CLIENT_CLAIM`] naming the chat). That token is
//! no account sign-in. It opens two things on this relay and nothing else:
//!
//! - [`CONNECTOR_CALL_PATH`] on a Cua Live computer its account owns, in path
//!   mode (`POST /m/<computer>/…`). No other caller opens that path. The computer
//!   reads the class and the chat from the assertion (`dcls`, `client`) and
//!   refuses the call unless its owner turned the connector on.
//! - `GET /v1/machines`, which answers with those computers, as
//!   [`ConnectorMachineView`]s.
//!
//! Off until `CUA_RELAY_OIDC_AUTHORIZED_PARTIES` lists [`CONNECTOR_PARTY`]. A
//! relay that accepts any client of its issuer does not accept this one.

use axum::extract::Request;
use axum::http::{header, HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use base64::Engine as _;
use serde::Serialize;

use crate::auth_log::{self, Reason, Route};
use crate::directory::{MachineRecord, Role};
use crate::oidc::Identity;
use crate::server::{account_token, Relay, RELAY_AUTHORIZATION_HEADER};

/// The OAuth client (`azp`) of the remote gateway.
pub const CONNECTOR_PARTY: &str = "cua-live-mcp";
/// The claim of the gateway's token that names the chat (the assertion's is
/// `client`). The identity provider signs it; no header stands in for it.
pub const CLIENT_CLAIM: &str = "cua_live_client";
/// The `dcls` claim of an assertion for a connected chat.
pub const CLASS_CONNECTOR: &str = "connector";
/// The one call a connected chat makes on a computer.
pub const CONNECTOR_CALL_PATH: &str = "/cua.live.v1.LiveConnector/Call";
/// Where a connected chat finds the computers it may call.
const MACHINES_PATH: &str = "/v1/machines";
/// The mark (`1`) of a computer that runs Cua Live, in [`MachineRecord::meta`].
pub const CUA_LIVE_META: &str = "cua.live";
/// Everything of that service is closed to every other caller.
const CONNECTOR_SERVICE: &[u8] = b"cua.live.v1.LiveConnector";
/// Maximum layers of percent-decoding applied by [`is_connector_path`], keeping
/// normalization linear in the request path length.
const MAX_DECODE_ROUNDS: usize = 4;

/// What a connected chat is told about everything that is not for it.
pub(crate) const ONLY_ITS_CALL: &str = "a connected chat cannot make this call";
/// What every other caller is told about the connector's call.
pub(crate) const ONLY_FOR_CHATS: &str = "only a connected chat can make this call";

/// The chats that can be connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectorClient {
    /// ChatGPT.
    ChatGpt,
    /// Claude.ai.
    Claude,
}

impl ConnectorClient {
    /// The chat a claim names, exactly as written.
    pub fn parse(client: &str) -> Option<Self> {
        match client {
            "chatgpt" => Some(Self::ChatGpt),
            "claude" => Some(Self::Claude),
            _ => None,
        }
    }

    /// The claim's value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChatGpt => "chatgpt",
            Self::Claude => "claude",
        }
    }
}

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_once(input: &[u8]) -> Option<Vec<u8>> {
    let first = input.iter().position(|&b| b == b'%')?;
    let mut out = Vec::with_capacity(input.len());
    out.extend_from_slice(&input[..first]);
    let mut i = first;
    let mut changed = false;
    while i < input.len() {
        if input[i] == b'%' && i + 2 < input.len() {
            if let (Some(hi), Some(lo)) = (hex_value(input[i + 1]), hex_value(input[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                changed = true;
                continue;
            }
        }
        out.push(input[i]);
        i += 1;
    }
    changed.then_some(out)
}

/// Whether `forwarded` (a raw path and optional query on the computer) belongs
/// to the connector.
///
/// `route_ex` passes the caller's path through without normalizing it, so this
/// drops any query or fragment, percent-decodes up to [`MAX_DECODE_ROUNDS`]
/// times (leaving `+` literal and preserving malformed `%` escapes), collapses
/// repeated slashes and backslashes, and resolves `.` / `..` segments before
/// matching the first segment prefix case-insensitively.
pub(crate) fn is_connector_path(forwarded: &str) -> bool {
    let path = forwarded.split(['?', '#']).next().unwrap_or(forwarded);
    let mut decoded = std::borrow::Cow::Borrowed(path.as_bytes());
    for _ in 0..MAX_DECODE_ROUNDS {
        match percent_decode_once(&decoded) {
            Some(next) => decoded = std::borrow::Cow::Owned(next),
            None => break,
        }
    }
    let mut segments: Vec<&[u8]> = Vec::new();
    for segment in decoded.split(|&b| b == b'/' || b == b'\\') {
        match segment {
            b"" | b"." => {}
            b".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    segments.first().is_some_and(|first| {
        first
            .get(..CONNECTOR_SERVICE.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(CONNECTOR_SERVICE))
    })
}

/// Whether a request is the connector's call: `POST /m/<computer>` and
/// [`CONNECTOR_CALL_PATH`], no query, no upgrade.
fn is_connector_call(method: &Method, uri: &Uri, headers: &HeaderMap) -> bool {
    *method == Method::POST
        && uri.query().is_none()
        && !headers.contains_key(header::UPGRADE)
        && uri
            .path()
            .strip_prefix("/m/")
            .and_then(|rest| rest.strip_suffix(CONNECTOR_CALL_PATH))
            .is_some_and(|id| !id.is_empty() && !id.contains('/'))
}

/// Whether a request is the connector's list of computers: `GET
/// /v1/machines`, no query, no upgrade.
fn is_connector_list(method: &Method, uri: &Uri, headers: &HeaderMap) -> bool {
    *method == Method::GET
        && uri.query().is_none()
        && !headers.contains_key(header::UPGRADE)
        && uri.path() == MACHINES_PATH
}

/// A computer as a connected chat sees it.
#[derive(Debug, Serialize)]
pub struct ConnectorMachineView {
    id: String,
    name: String,
    role: &'static str,
    online: bool,
    sharing: bool,
    confirmed: bool,
    meta: std::collections::BTreeMap<&'static str, &'static str>,
}

/// Whether a chat of `who` may know of `record`: it runs Cua Live and is their
/// own. A share, a team or a Space opens nothing to a chat.
pub(crate) fn may_reach(who: &Identity, record: &MachineRecord) -> bool {
    record.owner.id == who.account && record.meta.get(CUA_LIVE_META).is_some_and(|v| v == "1")
}

/// The computers a chat of `who` may call.
pub(crate) fn machines(relay: &Relay, who: &Identity) -> Vec<ConnectorMachineView> {
    relay
        .directory
        .visible_to(who)
        .into_iter()
        .filter(|(r, _)| may_reach(who, r) && !relay.directory.is_detached(r))
        .map(|(r, _)| ConnectorMachineView {
            online: crate::api::live(relay, &r).is_some(),
            id: r.id,
            name: r.name,
            role: Role::Owner.as_str(),
            sharing: r.sharing,
            confirmed: r.confirmed,
            meta: [(CUA_LIVE_META, "1")].into(),
        })
        .collect()
}

/// Who a connected chat's request is for, and which chat it is; else the
/// status and the message to refuse it with.
pub(crate) async fn caller(
    relay: &Relay,
    headers: &HeaderMap,
    route: Route,
) -> Result<(Identity, ConnectorClient), (StatusCode, String)> {
    let (Some(token), Some(oidc)) = (account_token(headers), &relay.config.oidc) else {
        return Err((StatusCode::FORBIDDEN, ONLY_FOR_CHATS.to_owned()));
    };
    relay.connector_for_token(oidc, token).await.map_err(|e| {
        auth_log::rejected(headers, route, e.reason, Some(&e.facts));
        if e.reason == Reason::UnauthorizedParty {
            (StatusCode::FORBIDDEN, e.message)
        } else {
            (
                StatusCode::UNAUTHORIZED,
                format!("invalid account token: {e}"),
            )
        }
    })
}

/// Whether `token` says it is the gateway's. Not verified: only good for
/// refusing. [`crate::oidc::OidcValidator`] decides whether it is.
fn says_connector(token: &str) -> bool {
    token
        .split('.')
        .nth(1)
        .and_then(|body| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(body)
                .ok()
        })
        .and_then(|body| serde_json::from_slice::<serde_json::Value>(&body).ok())
        .is_some_and(|claims| claims["azp"] == CONNECTOR_PARTY)
}

/// Whether the request carries the gateway's token in either account header.
pub(crate) fn presents_connector(headers: &HeaderMap) -> bool {
    [RELAY_AUTHORIZATION_HEADER, header::AUTHORIZATION.as_str()]
        .into_iter()
        .filter_map(|name| crate::server::bearer(headers, name))
        .any(says_connector)
}

/// Answers 403 to the gateway's token everywhere but on the connector's call
/// and its list of computers, before any route sees it: the relay's own API,
/// its admin and tunnel routes, share links and every other path of a computer.
pub(crate) async fn confine(request: Request, next: axum::middleware::Next) -> Response {
    if presents_connector(request.headers())
        && !is_connector_call(request.method(), request.uri(), request.headers())
        && !is_connector_list(request.method(), request.uri(), request.headers())
    {
        return crate::server::refuse_connector(request.uri(), request.headers());
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_two_chats_are_known_and_only_as_written() {
        for client in [ConnectorClient::ChatGpt, ConnectorClient::Claude] {
            assert_eq!(ConnectorClient::parse(client.as_str()), Some(client));
        }
        for other in ["", "ChatGPT", "Claude", "claude ", " chatgpt", "gemini"] {
            assert_eq!(ConnectorClient::parse(other), None, "{other:?}");
        }
    }

    #[test]
    fn the_connectors_call_is_one_method_on_one_path() {
        let none = HeaderMap::new();
        let call =
            |method: Method, uri: &str| is_connector_call(&method, &uri.parse().unwrap(), &none);
        let good = "/m/studio/cua.live.v1.LiveConnector/Call";
        assert!(call(Method::POST, good));
        for method in [Method::GET, Method::PUT, Method::OPTIONS, Method::CONNECT] {
            assert!(!call(method.clone(), good), "{method}");
        }
        for uri in [
            "/cua.live.v1.LiveConnector/Call",
            "/m//cua.live.v1.LiveConnector/Call",
            "/m/studio/x/cua.live.v1.LiveConnector/Call",
            "/m/studio//cua.live.v1.LiveConnector/Call",
            "/m/studio/cua.live.v1.LiveConnector/Call/",
            "/m/studio/cua.live.v1.LiveConnector/Call?ticket=v1.a.b",
            "/m/studio/cua.live.v1.LiveConnector/call",
            "/m/studio/cua.live.v1.LiveConnector/%43all",
            "/m/studio/cua.live.v1.LiveCompanion/Status",
        ] {
            assert!(!call(Method::POST, uri), "{uri}");
        }
        let mut upgrade = HeaderMap::new();
        upgrade.insert(header::UPGRADE, "websocket".parse().unwrap());
        assert!(!is_connector_call(
            &Method::POST,
            &good.parse().unwrap(),
            &upgrade
        ));
    }

    #[test]
    fn the_connectors_list_is_one_read() {
        let mut headers = HeaderMap::new();
        let list = |method: Method, uri: &str, headers: &HeaderMap| {
            is_connector_list(&method, &uri.parse().unwrap(), headers)
        };
        assert!(list(Method::GET, "/v1/machines", &headers));
        for method in [Method::HEAD, Method::POST, Method::DELETE, Method::OPTIONS] {
            assert!(!list(method.clone(), "/v1/machines", &headers), "{method}");
        }
        for uri in [
            "/v1/machines/",
            "/v1/machines?all=1",
            "/v1/machines/studio",
            "/m/studio/v1/machines",
        ] {
            assert!(!list(Method::GET, uri, &headers), "{uri}");
        }
        headers.insert(header::UPGRADE, "websocket".parse().unwrap());
        assert!(!list(Method::GET, "/v1/machines", &headers));
    }

    #[test]
    fn every_spelling_of_the_service_is_the_connectors() {
        for path in [
            CONNECTOR_CALL_PATH,
            "/cua.live.v1.LiveConnector",
            "/cua.live.v1.LiveConnector/Call?x=1",
            "/cua.live.v1.LiveConnector/Call#frag",
            "/cua.live.v1.LiveConnector/Other",
            "/cua.live.v1.LiveConnectorExtra/Call",
            "/CUA.live.v1.liveconnector/Call",
            "//cua.live.v1.LiveConnector/Call",
            "///cua.live.v1.LiveConnector/Call",
            "/\\cua.live.v1.LiveConnector/Call",
            "/%63ua.live.v1.LiveConnector/Call",
            "/%2fcua.live.v1.LiveConnector/Call",
            "/cua.live.v1.LiveConnector%2fCall",
            "/cua%2elive%2ev1%2eLiveConnector/Call",
            "/%2563ua.live.v1.LiveConnector/Call",
            "/%252563ua.live.v1.LiveConnector/Call",
            "/%2%3563ua.live.v1.LiveConnector/Call",
            "/./cua.live.v1.LiveConnector/Call",
            "/a/../cua.live.v1.LiveConnector/Call",
            "/share/pub/abc/../../../cua.live.v1.LiveConnector/Call",
            "/share/pub/abc/..%2f..%2f..%2fcua.live.v1.LiveConnector/Call",
            "/cua.live.v1.LiveConnector/Call/%ZZ",
        ] {
            assert!(is_connector_path(path), "{path}");
        }
        for path in [
            "/",
            "/cua.live.v1.LiveCompanion/Status",
            "/live/ws",
            "/é",
            "/%ff",
            "/files?next=/cua.live.v1.LiveConnector/Call",
            "/files/100%/report",
            "/share/pub/abc/cua.live.v1.LiveConnector/Call",
            "/cua.live.v1.LiveConnector/..",
            "/%2ecua.live.v1.LiveConnector/Call",
        ] {
            assert!(!is_connector_path(path), "{path}");
        }
    }
}
