//! env passthrough and media bridge.
//!
//! - `/v1/sandboxes/<name>/env/<grpc path>`: forwards any `cua.env.v1` call
//!   through the sandbox's env channel (which attaches the env token, the
//!   gateway bearer and the path prefix). The caller's
//!   daemon token never leaves the daemon. `/v1/sandboxes/<name>/env/media`
//!   WebSocket upgrades are relayed to the spacesd's `/media` socket.
//! - `/v1/sandboxes/<name>/svc/<service>/<path>` and
//!   `/v1/spaces/<key>/svc/<service>/<path>`: any HTTP request to a named
//!   service, streamed both ways with headers passed through (MCP streamable
//!   HTTP, SSE, anything else). The daemon attaches the route's credentials.
//!
//!   Besides the daemon's bearer, each env and service route takes a token of
//!   its own that opens nothing else ([`crate::service_grants`]).
//!
//!   Both passthroughs forward the path as the caller encoded it: `%2F` in a
//!   file name is not a separator, nor `%3F` a query ([`raw_rest`]).
//!
//!   Both passthroughs share the daemon's origin, so an answer may redirect
//!   only within the route it came through ([`contain_redirect`]).
//! - `/v1/bridge/media?ticket=<bridge ticket>`: relays a media session
//!   opened by `OpenMediaBridge`. The ticket is also accepted as the
//!   WebSocket subprotocol `cua.ticket.<ticket>` (browsers cannot set
//!   headers), or the legacy `rcdp.v2.ticket.<ticket>`.

use crate::{Error, server::Shared};
use axum::{
    body::Body as AxumBody,
    extract::{Path, Query, State, WebSocketUpgrade, ws},
    response::{IntoResponse, Response},
};
use futures_util::{SinkExt, StreamExt};
use http::{HeaderValue, Request, StatusCode};
use std::{collections::HashMap, sync::Arc};
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};
use tower::ServiceExt;

/// Ticket subprotocol prefix of the media wire (RCDP wire v2).
const TICKET_SUBPROTOCOL_PREFIX: &str = "cua.ticket.";
/// Legacy ticket subprotocol prefix, still accepted.
const LEGACY_TICKET_SUBPROTOCOL_PREFIX: &str = "rcdp.v2.ticket.";

/// The bridge ticket from a `cua.ticket.<ticket>` (or legacy
/// `rcdp.v2.ticket.<ticket>`) `Sec-WebSocket-Protocol` entry.
fn ticket_from_subprotocols(headers: &http::HeaderMap) -> Option<String> {
    headers
        .get_all(http::header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .find_map(|p| {
            p.strip_prefix(TICKET_SUBPROTOCOL_PREFIX)
                .or_else(|| p.strip_prefix(LEGACY_TICKET_SUBPROTOCOL_PREFIX))
                .map(str::to_string)
        })
}

/// Percent-encodes a path segment (sandbox names are usually plain). A
/// ref's `:` stays readable (`/v1/sandboxes/local:box/...`); it is a valid
/// path character.
pub(crate) fn encode_segment(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
        .replace("%3A", ":")
}

pub(crate) fn error_response(e: Error, grpc: bool) -> Response {
    if grpc {
        let mut r: Response<AxumBody> = e.to_status().into_http();
        r.headers_mut().insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/grpc"),
        );
        r
    } else {
        let code = match e {
            Error::NotFound(_) => StatusCode::NOT_FOUND,
            Error::Unauthenticated(_) => StatusCode::UNAUTHORIZED,
            Error::InvalidArgument(_) => StatusCode::BAD_REQUEST,
            Error::SpacesdNotAvailable(_) => StatusCode::BAD_GATEWAY,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (code, e.to_string()).into_response()
    }
}

/// The mount of a passthrough path, `/v1/{sandboxes|spaces}/<id>/<rest>`
/// split after `segments` segments: the raw prefix, without the slash that
/// must follow it.
fn mount_of<'a>(path: &'a str, route: &str, segments: usize) -> Option<&'a str> {
    let mut parts = path.strip_prefix('/')?.split('/');
    let (v1, kind, id, r) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    if v1 != "v1" || !matches!(kind, "sandboxes" | "spaces") || id.is_empty() || r != route {
        return None;
    }
    let (end, _) = path.match_indices('/').nth(segments)?;
    Some(&path[..end])
}

/// The route a request to a service came through
/// (`/v1/sandboxes/<name>/svc/<service>` or `/v1/spaces/<key>/svc/<service>`),
/// `None` for any other path.
pub(crate) fn service_mount(path: &str) -> Option<&str> {
    mount_of(path, "svc", 5).filter(|m| !m.ends_with('/'))
}

/// The same for the env passthrough (`/v1/sandboxes/<name>/env` or
/// `/v1/spaces/<key>/env`).
pub(crate) fn env_mount(path: &str) -> Option<&str> {
    mount_of(path, "env", 4)
}

/// Whether a decoded path has a `.` or `..` segment.
fn has_dot_segment(path: &str) -> bool {
    path.split(['/', '\\']).any(|s| matches!(s, "." | ".."))
}

/// `s` with its percent escapes decoded; `None` for a malformed escape.
fn percent_decoded(s: &str) -> Option<Vec<u8>> {
    let mut bytes = s.bytes();
    let mut out = Vec::with_capacity(s.len());
    while let Some(b) = bytes.next() {
        out.push(if b == b'%' {
            let mut digit = || char::from(bytes.next()?).to_digit(16);
            u8::try_from(digit()? * 16 + digit()?).ok()?
        } else {
            b
        });
    }
    Some(out)
}

/// What follows `mount` and its slash in a request's `path`, still encoded,
/// so it reaches the other side as the caller wrote it. Refused when what it
/// decodes to is not text, has a control character, or has a `.` or `..`
/// segment: a service URL can have a base path of its own (a provider's
/// gateway), and a request never climbs out of it.
fn raw_rest<'a>(mount: Option<&str>, path: &'a str) -> Result<&'a str, Error> {
    let bad = |why: &str| Error::InvalidArgument(why.into());
    let rest = mount
        .and_then(|m| path.strip_prefix(m)?.strip_prefix('/'))
        .ok_or_else(|| bad("not a passthrough path"))?;
    let decoded = percent_decoded(rest)
        .and_then(|b| String::from_utf8(b).ok())
        .ok_or_else(|| bad("the path has a malformed percent escape"))?;
    if decoded.chars().any(char::is_control) {
        return Err(bad("the path has a control character"));
    }
    if has_dot_segment(&decoded) {
        return Err(bad("the path has a dot segment"));
    }
    Ok(rest)
}

/// Where `location`, answered to a request for `path_and_query`, leads, as a
/// path on this origin; `None` when that is not under `mount`. The result is
/// the resolved path rather than the header as sent, so every client goes
/// where this check looked.
fn contained_location(mount: &str, path_and_query: &str, location: &str) -> Option<String> {
    let base = url::Url::parse(&format!("http://daemon.invalid{path_and_query}")).ok()?;
    let target = base.join(location).ok()?;
    let inside = target
        .path()
        .strip_prefix(mount)
        .is_some_and(|rest| rest.starts_with('/'));
    (inside
        && target.origin() == base.origin()
        && target.username().is_empty()
        && target.password().is_none())
    .then(|| target[url::Position::BeforePath..].to_string())
}

/// Keeps a redirect inside the route it was answered through. The Space
/// writes `Location`, but a client resolves it against the daemon's origin
/// and may repeat its credentials there, so a redirect that leaves `mount`
/// (or cannot be read) is refused. `false`: refuse it.
fn contain_redirect(
    mount: Option<&str>,
    path_and_query: &str,
    status: StatusCode,
    headers: &mut http::HeaderMap,
) -> bool {
    use http::header::LOCATION;
    if !status.is_redirection() || !headers.contains_key(LOCATION) {
        return true;
    }
    let contained = {
        let mut all = headers.get_all(LOCATION).iter();
        match (mount, all.next(), all.next()) {
            (Some(mount), Some(one), None) => one
                .to_str()
                .ok()
                .and_then(|l| contained_location(mount, path_and_query, l))
                .and_then(|l| HeaderValue::from_str(&l).ok()),
            _ => None,
        }
    };
    match contained {
        Some(l) => {
            headers.insert(LOCATION, l);
            true
        }
        None => false,
    }
}

const REDIRECT_REFUSED: &str = "the service answered with a redirect that leaves its own address";

/// The passthrough key of a Space id: URL-safe base64 of the id, so ids
/// with `/` and `:` survive every proxy and URL normalizer.
pub fn space_key(id: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(id.as_bytes())
}

pub(crate) fn space_from_key(key: &str) -> Result<String, Error> {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(key.as_bytes())
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .ok_or_else(|| Error::InvalidArgument(format!("bad Space key {key:?}")))
}

/// WebSocket routes of the spacesd a passthrough relays.
const WS_ROUTES: [&str; 4] = [
    cua_proto::metadata::MEDIA_WS_PATH,
    cua_proto::metadata::TUNNEL_WS_PATH,
    cua_proto::metadata::HOTSPOT_WS_PATH,
    cua_proto::metadata::VOLUME_WS_PATH,
];

pub(crate) fn is_grpc(req: &Request<AxumBody>) -> bool {
    req.headers()
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|c| c.starts_with("application/grpc"))
}

pub(crate) async fn split_upgrade(
    req: Request<AxumBody>,
) -> Result<(Request<AxumBody>, Option<WebSocketUpgrade>), Box<Response>> {
    let is_upgrade = req
        .headers()
        .get(http::header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    if !is_upgrade {
        return Ok((req, None));
    }
    use axum::extract::FromRequestParts;
    let (mut parts, body) = req.into_parts();
    match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(ws) => Ok((Request::from_parts(parts, body), Some(ws))),
        Err(e) => Err(Box::new(e.into_response())),
    }
}

fn path_and_query(uri: &http::Uri) -> &str {
    uri.path_and_query().map_or("/", |p| p.as_str())
}

/// Forwards one request (or WebSocket) to a spacesd connection.
pub(crate) async fn forward(
    client: &cua_spacesd_client::SpacesdClient,
    ws_headers: Vec<(String, String)>,
    req: Request<AxumBody>,
    ws: Option<WebSocketUpgrade>,
) -> Response {
    let grpc = ws.is_none() && is_grpc(&req);
    let path = match raw_rest(env_mount(req.uri().path()), req.uri().path()) {
        Ok(rest) => format!("/{}", rest.trim_start_matches('/')),
        Err(e) => return error_response(e, grpc),
    };
    if let Some(ws) = ws {
        if !WS_ROUTES.contains(&path.as_str()) {
            return error_response(
                Error::NotFound(format!("no WebSocket route {path:?}")),
                false,
            );
        }
        let query = req.uri().query().unwrap_or_default();
        let url = client.endpoint().ws_url(&format!("{path}?{query}"));
        return relay(ws, url, ws_headers, None, client.connect_timeout()).await;
    }
    let (mut parts, body) = req.into_parts();
    let asked = parts.uri.clone();
    let pq = match parts.uri.query() {
        Some(q) => format!("{path}?{q}"),
        None => path,
    };
    parts.uri = match format!("http://upstream.invalid{pq}").parse() {
        Ok(u) => u,
        Err(e) => return error_response(Error::InvalidArgument(e.to_string()), grpc),
    };
    // Never forward the daemon token or client-chosen upstream credentials.
    for h in [
        http::header::AUTHORIZATION.as_str(),
        cua_proto::metadata::ENV_AUTHORIZATION,
        "host",
    ] {
        parts.headers.remove(h);
    }
    let upstream = Request::from_parts(parts, tonic::body::Body::new(body));
    match client.channel().oneshot(upstream).await {
        Ok(resp) => {
            let (mut head, body) = resp.into_parts();
            if !contain_redirect(
                env_mount(asked.path()),
                path_and_query(&asked),
                head.status,
                &mut head.headers,
            ) {
                return error_response(Error::Env(REDIRECT_REFUSED.into()), grpc);
            }
            Response::from_parts(head, AxumBody::new(body))
        }
        Err(e) => error_response(Error::Env(e.to_string()), grpc),
    }
}

pub(crate) async fn env_passthrough(
    State(shared): State<Arc<Shared>>,
    Path((name, _)): Path<(String, String)>,
    req: Request<AxumBody>,
) -> Response {
    let (req, ws) = match split_upgrade(req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let attachment = match shared.runtime.env(&name, None).await {
        Ok(a) => a,
        Err(e) => return error_response(e, ws.is_none() && is_grpc(&req)),
    };
    forward(&attachment.client, attachment.ws_headers.clone(), req, ws).await
}

/// `/v1/spaces/<key>/env/<rest>`: the same passthrough for a registered
/// Space, with the Space's own credentials (env token, gateway bearer)
/// attached here.
pub(crate) async fn space_env_passthrough(
    State(shared): State<Arc<Shared>>,
    Path((key, _)): Path<(String, String)>,
    req: Request<AxumBody>,
) -> Response {
    let (req, ws) = match split_upgrade(req).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let grpc = ws.is_none() && is_grpc(&req);
    #[cfg(feature = "spaces")]
    {
        let space = match space_from_key(&key) {
            Ok(id) => match shared.runtime.spaces().space(&id).await {
                Ok(s) => s,
                Err(e) => return error_response(e.into(), grpc),
            },
            Err(e) => return error_response(e, grpc),
        };
        let headers = if ws.is_some() {
            match space.websocket_headers().await {
                Ok(h) => h,
                Err(e) => return error_response(e.into(), false),
            }
        } else {
            vec![]
        };
        let env = match space.spacesd() {
            Ok(env) => env,
            Err(e) => return error_response(e.into(), grpc),
        };
        forward(env, headers, req, ws).await
    }
    #[cfg(not(feature = "spaces"))]
    {
        let _ = (shared, key, req, space_from_key);
        error_response(
            Error::Unsupported("this daemon was built without Spaces".into()),
            grpc,
        )
    }
}

/// Forwards one HTTP request to `endpoint` + `/<rest>`, protocol
/// transparently: any method, the caller's end-to-end headers (hop-by-hop
/// ones and the daemon's own credentials dropped), the request body streamed
/// up and the response body streamed back as the service sends it, so SSE,
/// long-lived streams and large bodies pass through unchanged. Only the wait
/// for the response head is bounded. A redirect out of the service's route
/// answers 502 ([`contain_redirect`]).
async fn proxy(
    endpoint: cua_sandbox_core::ServiceEndpoint,
    daemon_token: &str,
    req: Request<AxumBody>,
) -> Response {
    use http_body_util::BodyExt;
    let (parts, body) = req.into_parts();
    let rest = match raw_rest(service_mount(parts.uri.path()), parts.uri.path()) {
        Ok(rest) => rest,
        Err(e) => return error_response(e, false),
    };
    let daemon_bearer = format!("Bearer {daemon_token}");
    let service_bearer = format!("Bearer {}", crate::service_grants::TOKEN_PREFIX);
    let headers: Vec<(String, String)> = parts
        .headers
        .iter()
        .filter(|(k, v)| {
            !(*k == http::header::AUTHORIZATION
                && (v.as_bytes() == daemon_bearer.as_bytes()
                    || v.as_bytes().starts_with(service_bearer.as_bytes())))
        })
        .filter_map(|(k, v)| Some((k.to_string(), v.to_str().ok()?.to_string())))
        .collect();
    let path = match parts.uri.query() {
        Some(q) => format!("/{rest}?{q}"),
        None => format!("/{rest}"),
    };
    let body = body
        .map_err(|e| Box::new(e) as cua_sandbox_core::http::BodyError)
        .boxed_unsync();
    match cua_sandbox_core::http::open(
        &endpoint,
        parts.method.as_str(),
        &path,
        &headers,
        body,
        Some(std::time::Duration::from_secs(120)),
    )
    .await
    {
        Ok(resp) => {
            let (mut head, body) = resp.into_parts();
            let hop: Vec<http::HeaderName> = head
                .headers
                .keys()
                .filter(|k| cua_sandbox_core::http::is_hop_by_hop(k.as_str()))
                .cloned()
                .collect();
            for k in hop {
                head.headers.remove(k);
            }
            if !contain_redirect(
                service_mount(parts.uri.path()),
                path_and_query(&parts.uri),
                head.status,
                &mut head.headers,
            ) {
                return (StatusCode::BAD_GATEWAY, REDIRECT_REFUSED).into_response();
            }
            Response::from_parts(head, AxumBody::new(body))
        }
        Err(e) => (StatusCode::BAD_GATEWAY, e.to_string()).into_response(),
    }
}

/// `/v1/sandboxes/<name>/svc/<service>/<rest>`: a request to a named service
/// of a sandbox, with its route and credentials (loopback, a provider's
/// access headers) attached here (see [`proxy`]).
pub(crate) async fn service_passthrough(
    State(shared): State<Arc<Shared>>,
    Path((name, service, _)): Path<(String, String, String)>,
    req: Request<AxumBody>,
) -> Response {
    let endpoint = match shared.runtime.service_endpoint(&name, &service).await {
        Ok(e) => e,
        Err(e) => return error_response(e, false),
    };
    proxy(endpoint, &shared.token, req).await
}

/// `/v1/spaces/<key>/svc/<service>/<rest>`: the same for a declared service
/// of a registered Space.
pub(crate) async fn space_service_passthrough(
    State(shared): State<Arc<Shared>>,
    Path((key, service, _)): Path<(String, String, String)>,
    req: Request<AxumBody>,
) -> Response {
    #[cfg(feature = "spaces")]
    {
        let space = match space_from_key(&key) {
            Ok(id) => match shared.runtime.spaces().space(&id).await {
                Ok(s) => s,
                Err(e) => return error_response(e.into(), false),
            },
            Err(e) => return error_response(e, false),
        };
        let Some(svc) = space.declared_services().get(&service).cloned() else {
            return error_response(
                Error::NotFound(format!("service {service:?} of {}", space.id())),
                false,
            );
        };
        let endpoint = match svc.endpoint().await {
            Ok(e) => e,
            Err(e) => return error_response(e.into(), false),
        };
        proxy(endpoint, &shared.token, req).await
    }
    #[cfg(not(feature = "spaces"))]
    {
        let _ = (shared, key, service, req, space_from_key);
        error_response(
            Error::Unsupported("this daemon was built without Spaces".into()),
            false,
        )
    }
}

pub(crate) async fn bridge_media(
    State(shared): State<Arc<Shared>>,
    Query(q): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
    req: Request<AxumBody>,
) -> Response {
    let from_protocol = ticket_from_subprotocols(req.headers());
    let Some(ticket) = q.get("ticket").cloned().or(from_protocol) else {
        return (StatusCode::UNAUTHORIZED, "missing bridge ticket").into_response();
    };
    let Some(bridge) = shared.take_bridge(&ticket) else {
        return (StatusCode::UNAUTHORIZED, "unknown or expired bridge ticket").into_response();
    };
    relay(
        ws,
        bridge.upstream_url,
        bridge.headers,
        Some("rcdp.v2".to_string()),
        bridge.connect_timeout,
    )
    .await
}

/// Connects upstream first (so auth failures surface as HTTP errors), then
/// accepts the client upgrade and pumps messages both ways. The upstream
/// socket follows the same `HTTP(S)_PROXY` / `NO_PROXY` routing as the
/// Space's RPC, and never falls back to a direct connection.
pub(crate) async fn relay(
    ws: WebSocketUpgrade,
    upstream_url: String,
    headers: Vec<(String, String)>,
    protocol: Option<String>,
    connect_timeout: std::time::Duration,
) -> Response {
    let mut request = match upstream_url.as_str().into_client_request() {
        Ok(r) => r,
        Err(e) => return (StatusCode::BAD_GATEWAY, e.to_string()).into_response(),
    };
    for (k, v) in &headers {
        if let (Ok(k), Ok(v)) = (
            http::HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            request.headers_mut().insert(k, v);
        }
    }
    let upstream = match cua_spacesd_client::connect_websocket(request, None, connect_timeout).await
    {
        Ok((s, _)) => s,
        Err(tungstenite::Error::Http(resp)) => {
            let code =
                StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            return (code, "upstream media socket refused the upgrade").into_response();
        }
        Err(e) => return (StatusCode::BAD_GATEWAY, e.to_string()).into_response(),
    };
    let ws = match protocol {
        Some(p) => ws.protocols([p]),
        None => ws,
    };
    ws.on_upgrade(move |client| pump(client, upstream))
}

async fn pump<S>(client: ws::WebSocket, upstream: tokio_tungstenite::WebSocketStream<S>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut up_tx, mut up_rx) = upstream.split();
    let (mut cl_tx, mut cl_rx) = client.split();
    let down = async {
        while let Some(Ok(m)) = up_rx.next().await {
            let Some(m) = to_axum(m) else { continue };
            let close = matches!(m, ws::Message::Close(_));
            if cl_tx.send(m).await.is_err() || close {
                break;
            }
        }
        let _ = cl_tx.close().await;
    };
    let up = async {
        while let Some(Ok(m)) = cl_rx.next().await {
            let m = to_tungstenite(m);
            let close = matches!(m, tungstenite::Message::Close(_));
            if up_tx.send(m).await.is_err() || close {
                break;
            }
        }
        let _ = up_tx.close().await;
    };
    tokio::select! {
        _ = down => {}
        _ = up => {}
    }
}

fn to_axum(m: tungstenite::Message) -> Option<ws::Message> {
    Some(match m {
        tungstenite::Message::Text(t) => ws::Message::Text(t.as_str().into()),
        tungstenite::Message::Binary(b) => ws::Message::Binary(b),
        tungstenite::Message::Ping(b) => ws::Message::Ping(b),
        tungstenite::Message::Pong(b) => ws::Message::Pong(b),
        tungstenite::Message::Close(c) => ws::Message::Close(c.map(|c| ws::CloseFrame {
            code: c.code.into(),
            reason: c.reason.as_str().into(),
        })),
        tungstenite::Message::Frame(_) => return None,
    })
}

fn to_tungstenite(m: ws::Message) -> tungstenite::Message {
    match m {
        ws::Message::Text(t) => tungstenite::Message::Text(t.as_str().into()),
        ws::Message::Binary(b) => tungstenite::Message::Binary(b),
        ws::Message::Ping(b) => tungstenite::Message::Ping(b),
        ws::Message::Pong(b) => tungstenite::Message::Pong(b),
        ws::Message::Close(c) => {
            tungstenite::Message::Close(c.map(|c| tungstenite::protocol::CloseFrame {
                code: c.code.into(),
                reason: c.reason.as_str().into(),
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(value: &str) -> http::HeaderMap {
        let mut h = http::HeaderMap::new();
        h.insert(http::header::SEC_WEBSOCKET_PROTOCOL, value.parse().unwrap());
        h
    }

    const MOUNT: &str = "/v1/sandboxes/local:box/svc/web";

    #[test]
    fn a_service_mount_is_the_raw_route_prefix() {
        assert_eq!(
            service_mount("/v1/sandboxes/local:box/svc/web/a/b"),
            Some(MOUNT)
        );
        assert_eq!(
            service_mount("/v1/spaces/a2V5/svc/mcp/mcp"),
            Some("/v1/spaces/a2V5/svc/mcp")
        );
        for path in [
            "/mcp",
            "/",
            "/v1/sandboxes/local:box/svc/web",
            "/v1/sandboxes/local:box/svc//x",
            "/v1/sandboxes//svc/web/x",
            "/v1/sandboxes/local:box/env/web/x",
            "/v1/other/local:box/svc/web/x",
            "//v1/sandboxes/local:box/svc/web/x",
            "/cua.daemon.v1.DaemonService/GetInfo",
        ] {
            assert_eq!(service_mount(path), None, "{path}");
        }
        assert_eq!(
            env_mount("/v1/spaces/a2V5/env/cua.env.v1.X/Y"),
            Some("/v1/spaces/a2V5/env")
        );
    }

    #[test]
    fn a_redirect_out_of_the_service_route_is_refused() {
        let asked = format!("{MOUNT}/page?q=1");
        for location in [
            "/mcp",
            "/",
            "../mcp",
            "../../mcp",
            "../../../../../../mcp",
            "%2e%2e/%2e%2e/mcp",
            "..\\..\\mcp",
            "\t/mcp",
            "//host/mcp",
            "\\\\host\\mcp",
            "http://127.0.0.1:52011/mcp",
            "http://127.0.0.1:52011/v1/sandboxes/local:box/svc/web/ok",
            "https://example.com/",
            "https:/v1/sandboxes/local:box/svc/web/ok",
            "http://user@daemon.invalid/v1/sandboxes/local:box/svc/web/ok",
            "http://daemon.invalid:81/v1/sandboxes/local:box/svc/web/ok",
            "javascript:alert(1)",
            "/v1/sandboxes/local:box/svc/other/x",
            "/v1/sandboxes/local:box/svc/web2/x",
            "/v1/sandboxes/local:box/svc/web",
            "/v1/sandboxes/local:box/svc/web/../../env/x",
            "/v1/sandboxes/local:other/svc/web/x",
            "/v1/spaces/a2V5/svc/web/x",
        ] {
            assert_eq!(
                contained_location(MOUNT, &asked, location),
                None,
                "{location:?}"
            );
        }
    }

    #[test]
    fn a_redirect_inside_the_service_route_is_kept() {
        let asked = format!("{MOUNT}/app/page?q=1");
        for (location, to) in [
            ("next", "/app/next"),
            ("./next/", "/app/next/"),
            ("../up?x=1#f", "/up?x=1#f"),
            ("?page=2", "/app/page?page=2"),
            ("/v1/sandboxes/local:box/svc/web/login", "/login"),
            ("/v1/sandboxes/local:box/svc/web/a/../b", "/b"),
        ] {
            assert_eq!(
                contained_location(MOUNT, &asked, location),
                Some(format!("{MOUNT}{to}")),
                "{location:?}"
            );
        }
    }

    #[test]
    fn only_one_readable_location_on_a_redirect_passes() {
        let asked = format!("{MOUNT}/app");
        let check = |status: u16, locations: &[&[u8]]| {
            let mut h = http::HeaderMap::new();
            for l in locations {
                h.append(http::header::LOCATION, HeaderValue::from_bytes(l).unwrap());
            }
            let status = StatusCode::from_u16(status).unwrap();
            contain_redirect(Some(MOUNT), &asked, status, &mut h)
        };
        for status in [301, 302, 303, 307, 308] {
            assert!(check(status, &[b"ok"]), "{status}");
            assert!(check(status, &[]), "{status}");
            assert!(!check(status, &[b"/mcp"]), "{status}");
            assert!(!check(status, &[b"ok", b"/mcp"]), "{status}");
            assert!(!check(status, &[b"\xff"]), "{status}");
        }
        assert!(check(201, &[b"/items/1"]), "not a redirect");
    }

    #[test]
    fn the_rest_of_a_path_stays_as_the_caller_encoded_it() {
        for rest in [
            "files/what%3Fnow.txt",
            "files/a%2Fb.txt",
            "files/two%20words.txt",
            "files/100%25.txt",
            "files/%252e%252e/x",
            "files/caf%C3%A9",
            "a//b/",
            "a;v=1/b+c",
            "",
        ] {
            let path = format!("{MOUNT}/{rest}");
            assert_eq!(raw_rest(service_mount(&path), &path).unwrap(), rest);
        }
        let path = "/v1/spaces/a2V5/env/a%2Fb%3Fc";
        assert_eq!(raw_rest(env_mount(path), path).unwrap(), "a%2Fb%3Fc");
    }

    #[test]
    fn a_path_that_cannot_be_forwarded_safely_is_refused() {
        for rest in [
            "..",
            "a/../b",
            "%2e%2e/b",
            "a/.%2E/b",
            "a%2F..%2Fb",
            "a%5C..%5Cb",
            "a/%2e",
            "a%00b",
            "a%0d%0ab",
            "a%7Fb",
            "a%",
            "a%2",
            "a%zz",
            "a%+1",
            "a%ff",
        ] {
            let path = format!("{MOUNT}/{rest}");
            let refused = raw_rest(service_mount(&path), &path);
            assert!(matches!(refused, Err(Error::InvalidArgument(_))), "{rest}");
        }
        assert!(raw_rest(None, "/mcp").is_err());
        assert!(raw_rest(Some("/v1/spaces/a/env"), "/v1/spaces/ab/env/x").is_err());
    }

    /// Answers the path and query it was asked for (as gRPC: the env channel
    /// passes nothing else on).
    async fn echo() -> cua_spacesd_client::SpacesdClient {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/base", listener.local_addr().unwrap());
        let app = axum::Router::new().fallback(|req: Request<AxumBody>| async move {
            let grpc = [(http::header::CONTENT_TYPE, "application/grpc")];
            (grpc, path_and_query(req.uri()).to_owned())
        });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let options = cua_spacesd_client::ConnectOptions::parse(&url)
            .unwrap()
            .transport(cua_spacesd_client::TransportPreference::Native)
            .probe(false);
        cua_spacesd_client::SpacesdClient::connect(options)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn the_env_passthrough_forwards_the_encoded_path() {
        let env = echo().await;
        let ask = |rest: &str| {
            let uri = format!("/v1/spaces/a2V5/env/{rest}");
            let req = Request::builder().uri(uri).body(AxumBody::empty()).unwrap();
            forward(&env, vec![], req, None)
        };
        for rest in [
            "files/what%3Fnow.txt",
            "files/a%2Fb.txt",
            "files/two%20words.txt?q=a%26b%3Fc",
        ] {
            let r = ask(rest).await;
            assert_eq!(r.status(), StatusCode::OK, "{rest}");
            let body = axum::body::to_bytes(r.into_body(), 4096).await.unwrap();
            assert_eq!(body, format!("/base/{rest}"));
        }
        for rest in ["%2e%2e/x", "a%2F..%2F..%2Fx", "a%00"] {
            assert_eq!(ask(rest).await.status(), StatusCode::BAD_REQUEST, "{rest}");
        }
    }

    #[test]
    fn dot_segments_are_seen_however_they_are_split() {
        for path in ["..", "a/../b", "./a", "a/..", "a\\..\\b"] {
            assert!(has_dot_segment(path), "{path}");
        }
        for path in ["", "a/b", "a..b/...", ".well-known/x"] {
            assert!(!has_dot_segment(path), "{path}");
        }
    }

    #[test]
    fn bridge_ticket_subprotocol_accepts_cua_and_legacy_prefixes() {
        assert_eq!(
            ticket_from_subprotocols(&headers("rcdp.v2, cua.ticket.abc")).as_deref(),
            Some("abc")
        );
        assert_eq!(
            ticket_from_subprotocols(&headers("rcdp.v2, rcdp.v2.ticket.abc")).as_deref(),
            Some("abc")
        );
        assert_eq!(ticket_from_subprotocols(&headers("rcdp.v2")), None);
        assert_eq!(ticket_from_subprotocols(&http::HeaderMap::new()), None);
    }
}
