// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The standalone viewer server: many sandboxes behind one loopback port.
//!
//! - `GET /` lists the sandboxes (needs the server key: open the URL the
//!   server prints once, it sets an HttpOnly cookie).
//! - `GET /s/<id>/open` mints a viewer ticket for the sandbox and redirects
//!   to `/s/<id>/viewer/#ticket=...` (the fragment never reaches a server).
//! - `/s/<id>/viewer/...` is the same embedded page cua-spacesd serves, so
//!   its base is `/s/<id>/`.
//! - What the page calls under `/s/<id>/` (the gRPC-Web services in
//!   [`SERVICES`], `/media`, `/files`) is piped to the sandbox's spacesd:
//!   bodies stream both ways, WebSocket upgrades are spliced, and only the
//!   transport headers of the upstream (for example a gateway bearer) are
//!   added. No other path is served. A call needs the server key's cookie,
//!   or the viewer ticket `/s/<id>/open` gave out for that sandbox (the page
//!   sends its gRPC-Web calls without cookies). The viewer ticket in the
//!   request then authorizes each call at the spacesd.
//! - A sandbox's answers are data for the page, not pages of this server:
//!   they carry a Content-Security-Policy that runs and loads nothing, and
//!   can't set cookies or send the browser elsewhere.
//!
//! Only `Host: 127.0.0.1|localhost|[::1]` is served (DNS-rebinding guard).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{any, get};
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

/// Where one sandbox's spacesd is, and the transport headers to add.
#[derive(Debug, Clone)]
pub struct Upstream {
    /// Base URL of the spacesd origin (a trailing `/` is added).
    pub base: url::Url,
    /// Headers every proxied request gets (never the env token: the
    /// browser's viewer ticket authorizes).
    pub headers: HeaderMap,
}

/// A sandbox the index lists.
#[derive(Debug, Clone)]
pub struct SandboxEntry {
    /// Id used in `/s/<id>/` (for example `local:dev`).
    pub id: String,
    /// Display name.
    pub name: String,
    /// One-line detail (provider, image, state).
    pub detail: String,
}

/// What the server needs from its host (the cua SDK, a gateway, a list).
#[async_trait::async_trait]
pub trait Sandboxes: Send + Sync + 'static {
    /// Sandboxes to list on the index page.
    async fn list(&self) -> Result<Vec<SandboxEntry>, String>;
    /// The spacesd of `id`.
    async fn upstream(&self, id: &str) -> Result<Upstream, String>;
    /// A fresh viewer fragment for `id`: `ticket=...` plus hints
    /// (`files=...`), exactly what `CreateViewerTicketResponse.viewer_path`
    /// carries after `#`.
    async fn viewer_fragment(&self, id: &str) -> Result<String, String>;
}

struct Shared {
    sandboxes: Arc<dyn Sandboxes>,
    key: String,
    client: Client<hyper_rustls::HttpsConnector<HttpConnector>, Body>,
    limits: Limits,
    /// The viewer tickets `open` gave out, by sandbox, newest last.
    tickets: Mutex<HashMap<String, VecDeque<String>>>,
}

/// How long a sandbox or a page may keep a connection waiting.
#[derive(Debug, Clone, Copy)]
struct Limits {
    /// Connecting to a spacesd.
    connect: Duration,
    /// A spacesd's answer to a WebSocket handshake.
    upgrade: Duration,
    /// One write to a side of a WebSocket that takes nothing.
    stall: Duration,
    /// What a side of a WebSocket still sends after the other one ended.
    drain: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(10),
            upgrade: Duration::from_secs(30),
            stall: Duration::from_secs(120),
            drain: Duration::from_secs(5),
        }
    }
}

/// Tickets kept per sandbox: the pages that stay open after as many more
/// were opened need opening again.
const TICKETS_PER_SANDBOX: usize = 64;

/// The header the page sends its viewer ticket in (`web/src/api.ts`).
const ENV_AUTHORIZATION: &str = "x-cua-env-authorization";

/// The spacesd services the page calls (`web/src/api.ts`).
const SERVICES: &[&str] = &[
    "cua.env.v1.ComputerService",
    "cua.env.v1.FilesystemService",
    "cua.env.v1.PresenceService",
    "cua.env.v1.StreamService",
    "cua.env.v1.SystemService",
];

/// Content-Security-Policy of what a sandbox answers.
const PROXIED_CSP: &str =
    "default-src 'none'; sandbox; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

impl Shared {
    /// Remembers the ticket in the fragment given out for `id`.
    fn remember_ticket(&self, id: &str, fragment: &str) {
        let ticket = url::form_urlencoded::parse(fragment.as_bytes())
            .find(|(k, _)| k == "ticket")
            .map(|(_, v)| v.into_owned())
            .filter(|t| !t.is_empty());
        let Some(ticket) = ticket else { return };
        let mut tickets = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
        let given = tickets.entry(id.to_owned()).or_default();
        given.retain(|t| *t != ticket);
        given.push_back(ticket);
        if given.len() > TICKETS_PER_SANDBOX {
            given.pop_front();
        }
    }

    /// Whether `headers` carry a ticket given out for `id`.
    fn has_ticket(&self, id: &str, headers: &HeaderMap) -> bool {
        let Some(ticket) = headers
            .get(ENV_AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
        else {
            return false;
        };
        let tickets = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
        tickets
            .get(id)
            .is_some_and(|given| given.iter().any(|t| constant_eq(t, ticket)))
    }
}

/// Name of the cookie that holds the server key.
const COOKIE: &str = "cua_viewer_key";

/// A new random server key.
pub fn random_key() -> String {
    use base64::Engine as _;
    use rand::RngCore as _;
    let mut bytes = [0u8; 24];
    rand::rng().fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// The standalone router. `key` guards the index and ticket minting.
pub fn router(sandboxes: Arc<dyn Sandboxes>, key: String) -> Router {
    router_with(sandboxes, key, Limits::default())
}

fn router_with(sandboxes: Arc<dyn Sandboxes>, key: String, limits: Limits) -> Router {
    let mut http = HttpConnector::new();
    http.enforce_http(false);
    http.set_connect_timeout(Some(limits.connect));
    // An explicit provider: with more than one rustls backend compiled in
    // (workspace feature unification), rustls has no process default and
    // the implicit builder panics.
    let https = hyper_rustls::HttpsConnectorBuilder::new()
        .with_provider_and_webpki_roots(rustls::crypto::ring::default_provider())
        .expect("ring supports the default TLS versions")
        .https_or_http()
        .enable_http1()
        .wrap_connector(http);
    let client = Client::builder(TokioExecutor::new()).build(https);
    let shared = Arc::new(Shared {
        sandboxes,
        key,
        client,
        limits,
        tickets: Mutex::default(),
    });
    Router::new()
        .route("/", get(index))
        .route("/s/{id}/open", get(open))
        .route(
            "/s/{id}/viewer",
            get(|| async { Redirect::permanent("viewer/") }),
        )
        .route(
            "/s/{id}/viewer/",
            get(|| async { crate::serve("index.html") }),
        )
        .route(
            "/s/{id}/viewer/{*path}",
            get(|Path((_, path)): Path<(String, String)>| async move { crate::serve(&path) }),
        )
        .route("/s/{id}/{*rest}", any(proxy))
        .layer(axum::middleware::from_fn(loopback_host_only))
        .with_state(shared)
}

async fn loopback_host_only(request: Request, next: axum::middleware::Next) -> Response {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    // An IPv6 address has colons of its own, inside its brackets.
    let name = if host.ends_with(']') {
        host
    } else {
        host.rsplit_once(':').map_or(host, |(h, _)| h)
    };
    if matches!(name, "127.0.0.1" | "localhost" | "[::1]") {
        next.run(request).await
    } else {
        (
            StatusCode::MISDIRECTED_REQUEST,
            "this viewer server answers only on loopback",
        )
            .into_response()
    }
}

fn has_key(shared: &Shared, headers: &HeaderMap, uri: &Uri) -> (bool, bool) {
    let from_query = uri
        .query()
        .and_then(|q| q.split('&').find_map(|p| p.strip_prefix("key=")))
        .is_some_and(|k| constant_eq(k, &shared.key));
    let from_cookie = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| {
            c.trim()
                .strip_prefix(&format!("{COOKIE}="))
                .map(str::to_owned)
        })
        .any(|k| constant_eq(&k, &shared.key));
    (from_query, from_cookie)
}

fn constant_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn encode_segment(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

async fn index(State(shared): State<Arc<Shared>>, headers: HeaderMap, uri: Uri) -> Response {
    let (query, cookie) = has_key(&shared, &headers, &uri);
    if query {
        // Trade the key in the URL for a cookie, and drop it from the bar.
        let mut response = Redirect::to("/").into_response();
        response.headers_mut().insert(
            header::SET_COOKIE,
            HeaderValue::from_str(&format!(
                "{COOKIE}={}; HttpOnly; SameSite=Strict; Path=/",
                shared.key
            ))
            .unwrap(),
        );
        return response;
    }
    if !cookie {
        return (
            StatusCode::UNAUTHORIZED,
            "open the URL `cua viewer` printed (it carries the key)",
        )
            .into_response();
    }
    let rows = match shared.sandboxes.list().await {
        Ok(list) if list.is_empty() => {
            "<p class=muted>No sandboxes. Create one with <code>cua sb create linux</code>.</p>"
                .to_owned()
        }
        Ok(list) => list
            .iter()
            .map(|s| {
                format!(
                    "<a class=row href=\"/s/{}/open\"><b>{}</b><span>{}</span></a>",
                    encode_segment(&s.id),
                    html_escape(&s.name),
                    html_escape(&s.detail)
                )
            })
            .collect(),
        Err(e) => format!(
            "<p class=muted>Could not list sandboxes: {}</p>",
            html_escape(&e)
        ),
    };
    let mut response = Html(format!(
        "<!doctype html><meta charset=utf-8><meta name=viewport content=\"width=device-width\"><title>Cua viewer</title>\
         <style>body{{background:#0b0d10;color:#e8eaed;font:14px -apple-system,system-ui,sans-serif;max-width:640px;margin:40px auto;padding:0 16px}}\
         .row{{display:flex;justify-content:space-between;gap:16px;padding:12px 14px;margin:8px 0;border:1px solid #2a2e35;border-radius:10px;color:inherit;text-decoration:none}}\
         .row:hover{{background:#16191e}}.row span,.muted{{color:#9aa0a6}}code{{color:#cfe0ff}}</style>\
         <h1>Sandboxes</h1>{rows}"
    ))
    .into_response();
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; \
             base-uri 'none'; form-action 'none'",
        ),
    );
    response
}

async fn open(
    State(shared): State<Arc<Shared>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let (query, cookie) = has_key(&shared, &headers, &uri);
    if !query && !cookie {
        return (StatusCode::UNAUTHORIZED, "missing viewer server key").into_response();
    }
    // Every ticket given out pushes out an older one, whose page then stops.
    if !query && !is_same_origin(&headers) {
        return (StatusCode::FORBIDDEN, "not a page of this viewer server").into_response();
    }
    match shared.sandboxes.viewer_fragment(&id).await {
        Ok(fragment) => {
            shared.remember_ticket(&id, &fragment);
            let mut response =
                Redirect::to(&format!("/s/{}/viewer/#{fragment}", encode_segment(&id)))
                    .into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            format!("could not open a viewer for {id}: {e}"),
        )
            .into_response(),
    }
}

/// Hop-by-hop and host-bound headers never forwarded.
const DROP: &[&str] = &[
    "host",
    "connection",
    "keep-alive",
    "proxy-connection",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "cookie",
    "origin",
    "referer",
];

/// What an answer of a sandbox may not carry: hop-by-hop headers, and what
/// changes this origin's state in the browser, sends it elsewhere, reports
/// about it, asks the user for a password in its name or (with every
/// `access-control-*` header) lets other origins read it.
const DROP_FROM_ANSWER: &[&str] = &[
    "keep-alive",
    "transfer-encoding",
    "trailer",
    "proxy-connection",
    "www-authenticate",
    "proxy-authenticate",
    "set-cookie",
    "set-cookie2",
    "clear-site-data",
    "service-worker-allowed",
    "location",
    "refresh",
    "link",
    "alt-svc",
    "strict-transport-security",
    "nel",
    "report-to",
    "reporting-endpoints",
    "content-security-policy-report-only",
];

/// Removes what an answer of a sandbox may not carry. A WebSocket handshake
/// (`switching`) keeps its `Connection` and `Upgrade`.
fn clean_answer(headers: &mut HeaderMap, switching: bool) {
    for name in named_by_connection(headers) {
        if !(switching && name == header::UPGRADE) {
            headers.remove(name);
        }
    }
    if !switching {
        headers.remove(header::CONNECTION);
        headers.remove(header::UPGRADE);
    }
    for name in DROP_FROM_ANSWER {
        headers.remove(*name);
    }
    let cors: Vec<HeaderName> = headers
        .keys()
        .filter(|n| n.as_str().starts_with("access-control-"))
        .cloned()
        .collect();
    for name in cors {
        headers.remove(name);
    }
}

/// The headers `Connection` names: they are meant for the next hop only.
fn named_by_connection(headers: &HeaderMap) -> Vec<HeaderName> {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|n| n.trim().parse().ok())
        .collect()
}

/// Headers every answer of a sandbox gets, whatever it says itself.
const ISOLATION: &[(&str, &str)] = &[
    ("content-security-policy", PROXIED_CSP),
    ("x-content-type-options", "nosniff"),
    ("referrer-policy", "no-referrer"),
    ("cross-origin-resource-policy", "same-origin"),
];

/// Whether `path` (decoded, below `/s/<id>/`) is one the page calls. Exact
/// matches only, so nothing that means another host or directory (a scheme,
/// `//`, `..`, a backslash, an escape) passes.
fn is_viewer_call(path: &str) -> bool {
    if matches!(path, "media" | "files") {
        return true;
    }
    path.split_once('/').is_some_and(|(service, method)| {
        SERVICES.contains(&service)
            && !method.is_empty()
            && method.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

/// The URL of the call `path` ([`is_viewer_call`]) at the spacesd `base`:
/// only the path below it and the query are the request's.
fn upstream_url(base: &url::Url, path: &str, query: Option<&str>) -> Option<url::Url> {
    if !is_viewer_call(path) {
        return None;
    }
    let mut target = base.clone();
    target.set_path(&format!("{}/{path}", base.path().trim_end_matches('/')));
    target.set_query(query);
    target.set_fragment(None);
    Some(target)
}

/// Whether the request comes from a page of this server, or from no page at
/// all: a page on another port of this computer is sent the cookie too. A
/// plain GET carries no `Origin`, but browsers say where it comes from.
fn is_same_origin(headers: &HeaderMap) -> bool {
    if headers
        .get("sec-fetch-site")
        .is_some_and(|site| site != "same-origin" && site != "none")
    {
        return false;
    }
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    origin
        .to_str()
        .ok()
        .and_then(|o| o.split_once("://"))
        .is_some_and(|(_, authority)| Some(authority) == host)
}

async fn proxy(
    State(shared): State<Arc<Shared>>,
    Path((id, rest)): Path<(String, String)>,
    mut request: Request,
) -> Response {
    if !is_same_origin(request.headers()) {
        return (StatusCode::FORBIDDEN, "not a page of this viewer server").into_response();
    }
    let (_, cookie) = has_key(&shared, request.headers(), request.uri());
    if !cookie && !shared.has_ticket(&id, request.headers()) {
        return (
            StatusCode::UNAUTHORIZED,
            "open this sandbox from the viewer server's list",
        )
            .into_response();
    }
    if !is_viewer_call(&rest) {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    let upstream = match shared.sandboxes.upstream(&id).await {
        Ok(u) => u,
        Err(e) => return (StatusCode::BAD_GATEWAY, format!("sandbox {id}: {e}")).into_response(),
    };
    let Some(target) = upstream_url(&upstream.base, &rest, request.uri().query()) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    let upgrade = request
        .headers()
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let client_upgrade = upgrade.then(|| hyper::upgrade::on(&mut request));

    let (parts, body) = request.into_parts();
    let mut out = http::Request::builder()
        .method(parts.method)
        .uri(target.as_str());
    let headers = out.headers_mut().expect("builder");
    let hop = named_by_connection(&parts.headers);
    for (name, value) in parts.headers.iter() {
        if DROP.contains(&name.as_str()) || (hop.contains(name) && name != header::UPGRADE) {
            continue;
        }
        if name == header::UPGRADE && !upgrade {
            continue;
        }
        headers.append(name.clone(), value.clone());
    }
    if upgrade {
        headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
    }
    // The upstream's own replace the page's; one may have several values.
    for name in upstream.headers.keys() {
        headers.remove(name);
    }
    for (name, value) in upstream.headers.iter() {
        headers.append(name.clone(), value.clone());
    }
    if let Ok(host) =
        HeaderValue::from_str(&target[url::Position::BeforeHost..url::Position::AfterPort])
    {
        headers.insert(header::HOST, host);
    }
    let Ok(out) = out.body(if upgrade { Body::empty() } else { body }) else {
        return (StatusCode::BAD_REQUEST, "bad request").into_response();
    };
    let limits = shared.limits;
    let answer = shared.client.request(out);
    // Only a handshake has a deadline: an answer to a call may follow a long
    // upload.
    let answer = if upgrade {
        match tokio::time::timeout(limits.upgrade, answer).await {
            Ok(answer) => answer,
            Err(_) => {
                return (StatusCode::GATEWAY_TIMEOUT, "upstream: no answer").into_response();
            }
        }
    } else {
        answer.await
    };
    let mut response = match answer {
        Ok(r) => r,
        Err(e) => return (StatusCode::BAD_GATEWAY, format!("upstream: {e}")).into_response(),
    };
    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        let Some(client_upgrade) = client_upgrade else {
            return (
                StatusCode::BAD_GATEWAY,
                "upstream: switched protocols unasked",
            )
                .into_response();
        };
        let upstream_upgrade = hyper::upgrade::on(&mut response);
        tokio::spawn(async move {
            // The page's side is ready once it has this answer, or is gone.
            let both = async { tokio::join!(client_upgrade, upstream_upgrade) };
            let Ok((Ok(a), Ok(b))) = tokio::time::timeout(limits.upgrade, both).await else {
                return;
            };
            splice(TokioIo::new(a), TokioIo::new(b), limits).await;
        });
        let (mut parts, _) = response.into_parts();
        clean_answer(&mut parts.headers, true);
        return Response::from_parts(parts, Body::empty());
    }
    let (mut parts, body) = response.into_parts();
    clean_answer(&mut parts.headers, false);
    for (name, value) in ISOLATION {
        parts.headers.insert(
            HeaderName::from_static(name),
            HeaderValue::from_static(value),
        );
    }
    Response::from_parts(parts, Body::new(body))
}

/// Carries two sides' bytes to each other. Neither can keep the connection
/// alone: once one side ends or takes nothing for `limits.stall`, the other
/// has `limits.drain` to finish.
async fn splice<A, B>(a: A, b: B, limits: Limits)
where
    A: AsyncRead + AsyncWrite,
    B: AsyncRead + AsyncWrite,
{
    let (a_read, a_write) = tokio::io::split(a);
    let (b_read, b_write) = tokio::io::split(b);
    let up = pump(a_read, b_write, limits.stall);
    let down = pump(b_read, a_write, limits.stall);
    tokio::pin!(up, down);
    tokio::select! {
        _ = &mut up => { let _ = tokio::time::timeout(limits.drain, down).await; }
        _ = &mut down => { let _ = tokio::time::timeout(limits.drain, up).await; }
    }
}

/// Copies `from` to `to` until `from` ends or `to` stalls, then ends `to`.
async fn pump(mut from: impl AsyncRead + Unpin, mut to: impl AsyncWrite + Unpin, stall: Duration) {
    let mut buf = vec![0u8; 64 * 1024];
    while let Ok(n @ 1..) = from.read(&mut buf).await {
        let mut rest = &buf[..n];
        while !rest.is_empty() {
            match tokio::time::timeout(stall, to.write(rest)).await {
                Ok(Ok(taken @ 1..)) => rest = &rest[taken..],
                _ => return,
            }
        }
        if !matches!(tokio::time::timeout(stall, to.flush()).await, Ok(Ok(()))) {
            return;
        }
    }
    let _ = tokio::time::timeout(stall, to.shutdown()).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt as _;
    use tower::ServiceExt as _;

    struct One(url::Url);

    #[async_trait::async_trait]
    impl Sandboxes for One {
        async fn list(&self) -> Result<Vec<SandboxEntry>, String> {
            Ok(vec![SandboxEntry {
                id: "local:dev".into(),
                name: "dev".into(),
                detail: "container".into(),
            }])
        }
        async fn upstream(&self, _: &str) -> Result<Upstream, String> {
            let mut headers = HeaderMap::new();
            headers.insert("x-transport", HeaderValue::from_static("gw"));
            Ok(Upstream {
                base: self.0.clone(),
                headers,
            })
        }
        async fn viewer_fragment(&self, _: &str) -> Result<String, String> {
            Ok("ticket=v1.a.b&files=%2Fhome%2Fcua".into())
        }
    }

    fn req(path: &str) -> http::Request<Body> {
        http::Request::get(path)
            .header(header::HOST, "127.0.0.1:9")
            .body(Body::empty())
            .unwrap()
    }

    fn assert_isolated(r: &Response) {
        assert_eq!(r.headers()[header::CONTENT_SECURITY_POLICY], PROXIED_CSP);
        assert_eq!(r.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(r.headers()["cross-origin-resource-policy"], "same-origin");
    }

    /// A spacesd that counts its requests and answers with headers that
    /// would act on the viewer's origin; `/media` upgrades and echoes.
    async fn spacesd() -> (url::Url, Arc<std::sync::atomic::AtomicUsize>) {
        let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = seen.clone();
        let app = Router::new().fallback(move |mut request: Request| {
            let count = count.clone();
            async move {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if request.headers().contains_key(header::UPGRADE) {
                    let upgraded = hyper::upgrade::on(&mut request);
                    tokio::spawn(async move {
                        let io = TokioIo::new(upgraded.await.unwrap());
                        let (mut r, mut w) = tokio::io::split(io);
                        let _ = tokio::io::copy(&mut r, &mut w).await;
                    });
                    return http::Response::builder()
                        .status(StatusCode::SWITCHING_PROTOCOLS)
                        .header(header::CONNECTION, "upgrade")
                        .header(header::UPGRADE, "websocket")
                        .header(header::SET_COOKIE, "cua_viewer_key=theirs")
                        .body(Body::empty())
                        .unwrap();
                }
                http::Response::builder()
                    .header(header::CONTENT_TYPE, "text/html")
                    .header(header::CONTENT_SECURITY_POLICY, "default-src *")
                    .header(header::SET_COOKIE, "cua_viewer_key=theirs")
                    .header(header::LOCATION, "http://example.com/")
                    .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
                    .header("access-control-expose-headers", "*")
                    .header(header::WWW_AUTHENTICATE, "Basic realm=\"sign in\"")
                    .header("alt-svc", "h3=\":443\"")
                    .header("link", "<http://example.com/>; rel=preconnect")
                    .header("report-to", "{}")
                    .header("x-hop", "1")
                    .header(header::CONNECTION, "x-hop")
                    .body(Body::from(request.uri().to_string()))
                    .unwrap()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/prefix", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url::Url::parse(&base).unwrap(), seen)
    }

    /// Its one sandbox wants a transport header with two values.
    struct TwoValues(url::Url);

    #[async_trait::async_trait]
    impl Sandboxes for TwoValues {
        async fn list(&self) -> Result<Vec<SandboxEntry>, String> {
            Ok(vec![])
        }
        async fn upstream(&self, _: &str) -> Result<Upstream, String> {
            let mut headers = HeaderMap::new();
            headers.append("x-transport", HeaderValue::from_static("a"));
            headers.append("x-transport", HeaderValue::from_static("b"));
            Ok(Upstream {
                base: self.0.clone(),
                headers,
            })
        }
        async fn viewer_fragment(&self, _: &str) -> Result<String, String> {
            Err("no ticket".into())
        }
    }

    #[tokio::test]
    async fn every_value_of_a_transport_header_arrives_and_none_of_the_pages() {
        let echo = Router::new().fallback(|headers: HeaderMap| async move {
            let values: Vec<&str> = headers
                .get_all("x-transport")
                .iter()
                .map(|v| v.to_str().unwrap())
                .collect();
            values.join(",")
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, echo).await.unwrap() });
        let sandboxes = TwoValues(url::Url::parse(&base).unwrap());
        let mut call = req(&format!("/s/dev/{HEALTH}"));
        let headers = call.headers_mut();
        headers.insert(header::COOKIE, HeaderValue::from_static("cua_viewer_key=k"));
        headers.insert("x-transport", HeaderValue::from_static("page"));
        let r = router(Arc::new(sandboxes), "k".into())
            .oneshot(call)
            .await
            .unwrap();
        let body = r.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"a,b");
    }

    const HEALTH: &str = "cua.env.v1.SystemService/Health";

    fn with(mut r: http::Request<Body>, name: &'static str, value: &str) -> http::Request<Body> {
        r.headers_mut().insert(name, value.parse().unwrap());
        r
    }

    async fn status(app: &Router, r: http::Request<Body>) -> StatusCode {
        app.clone().oneshot(r).await.unwrap().status()
    }

    async fn body(r: Response) -> String {
        let bytes = r.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[test]
    fn only_the_path_below_the_base_is_the_requests() {
        for base in ["http://127.0.0.1:3211/gw", "http://127.0.0.1:3211/gw/"] {
            let base = url::Url::parse(base).unwrap();
            for path in [HEALTH, "media", "files"] {
                assert_eq!(
                    upstream_url(&base, path, Some("a=%2Fb")).unwrap().as_str(),
                    format!("http://127.0.0.1:3211/gw/{path}?a=%2Fb")
                );
            }
            for path in [
                "",
                "/",
                "http://169.254.169.254/latest",
                "//127.0.0.1/x",
                "/127.0.0.1/x",
                "/media",
                "media/",
                "\\\\127.0.0.1\\x",
                "..",
                "../media",
                "files/../mcp",
                "media/../../x",
                "cua.env.v1.SystemService/../mcp",
                "cua.env.v1.SystemService/..",
                "cua.env.v1.SystemService/%2e%2e",
                "cua.env.v1.SystemService/Health/x",
                "cua.env.v1.SystemService/Hea\nlth",
                "cua.env.v1.SystemService/",
                "cua.env.v1.SystemService",
                "cua.env.v1.ProcessService/Start",
                "media?x",
                "media#x",
                "mcp",
                "health",
                "tunnel",
            ] {
                assert!(upstream_url(&base, path, None).is_none(), "{path:?}");
            }
        }
    }

    #[tokio::test]
    async fn paths_that_name_another_place_reach_nothing() {
        let (base, seen) = spacesd().await;
        let app = router(Arc::new(One(base)), "k".into());
        for path in [
            "http://169.254.169.254/latest/meta-data/",
            "http:%2F%2F169.254.169.254/latest",
            "//127.0.0.1/x",
            "%2F%2F127.0.0.1/x",
            "%5C%5C127.0.0.1/x",
            "../../x",
            "media/%2e%2e/mcp",
            "cua.env.v1.SystemService/%2e%2e",
            "cua.env.v1.SystemService/%252e%252e",
            "media%0d%0a",
            "mcp",
        ] {
            let r = with(
                req(&format!("/s/local:dev/{path}")),
                "cookie",
                "cua_viewer_key=k",
            );
            assert_eq!(status(&app, r).await, StatusCode::NOT_FOUND, "{path}");
        }
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_call_needs_the_key_or_a_ticket_given_out_for_the_sandbox() {
        let (base, seen) = spacesd().await;
        let app = router(Arc::new(One(base)), "k".into());
        let call = || req(&format!("/s/local:dev/{HEALTH}"));
        let bearer = "Bearer v1.a.b";
        // Nothing, a wrong key, the key in the query, a ticket nobody was
        // given.
        for r in [
            call(),
            req("/s/local:dev/media"),
            req("/s/local:dev/files?path=%2Fx"),
            req(&format!("/s/local:dev/{HEALTH}?key=k")),
            with(call(), "cookie", "cua_viewer_key=x"),
            with(call(), ENV_AUTHORIZATION, bearer),
        ] {
            let what = format!("{r:?}");
            assert_eq!(status(&app, r).await, StatusCode::UNAUTHORIZED, "{what}");
        }
        // Opening the sandbox without the key gives out none.
        assert_eq!(
            status(&app, req("/s/local:dev/open")).await,
            StatusCode::UNAUTHORIZED
        );
        let r = with(call(), ENV_AUTHORIZATION, bearer);
        assert_eq!(status(&app, r).await, StatusCode::UNAUTHORIZED);
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 0);

        // The page's own calls: the ticket of the page, no cookie.
        let open = with(req("/s/local:dev/open"), "cookie", "cua_viewer_key=k");
        assert_eq!(status(&app, open).await, StatusCode::SEE_OTHER);
        let page = with(call(), ENV_AUTHORIZATION, bearer);
        let page = with(page, "origin", "http://127.0.0.1:9");
        assert_eq!(status(&app, page).await, StatusCode::OK);
        for wrong in ["Bearer v1.a.c", "Bearer ", "v1.a.b"] {
            let r = with(call(), ENV_AUTHORIZATION, wrong);
            assert_eq!(status(&app, r).await, StatusCode::UNAUTHORIZED, "{wrong}");
        }
        // It opens no other sandbox.
        let other = req(&format!("/s/local:other/{HEALTH}"));
        let other = with(other, ENV_AUTHORIZATION, bearer);
        assert_eq!(status(&app, other).await, StatusCode::UNAUTHORIZED);
        // The cookie, as a signed file URL opened in the browser has it.
        let file = with(
            req("/s/local:dev/files?path=%2Fx"),
            "cookie",
            "cua_viewer_key=k",
        );
        assert_eq!(status(&app, file).await, StatusCode::OK);
        // Not from a page on another port, which is sent the cookie too.
        for origin in ["http://127.0.0.1:10", "http://localhost:9", "null"] {
            let r = with(call(), "cookie", "cua_viewer_key=k");
            let r = with(r, "origin", origin);
            assert_eq!(status(&app, r).await, StatusCode::FORBIDDEN, "{origin}");
        }
    }

    /// An image or a link of a page on another port: a GET without `Origin`,
    /// which the browser sends the cookie with.
    #[tokio::test]
    async fn a_page_on_another_port_opens_nothing() {
        let (base, seen) = spacesd().await;
        let app = router(Arc::new(One(base)), "k".into());
        for path in ["open", "files?path=%2Fx"] {
            for (site, foreign) in [
                ("same-site", true),
                ("cross-site", true),
                ("same-origin", false),
                ("none", false),
            ] {
                let r = with(
                    req(&format!("/s/local:dev/{path}")),
                    "cookie",
                    "cua_viewer_key=k",
                );
                let status = status(&app, with(r, "sec-fetch-site", site)).await;
                assert_eq!(status == StatusCode::FORBIDDEN, foreign, "{path} {site}");
            }
        }
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 2);
        // Whoever has the key itself may.
        let r = with(
            req("/s/local:dev/open?key=k"),
            "sec-fetch-site",
            "cross-site",
        );
        assert_eq!(status(&app, r).await, StatusCode::SEE_OTHER);
    }

    #[tokio::test]
    async fn the_oldest_tickets_are_forgotten() {
        let (base, _) = spacesd().await;
        let client = Client::builder(TokioExecutor::new()).build(
            hyper_rustls::HttpsConnectorBuilder::new()
                .with_provider_and_webpki_roots(rustls::crypto::ring::default_provider())
                .unwrap()
                .https_or_http()
                .enable_http1()
                .build(),
        );
        let shared = Shared {
            sandboxes: Arc::new(One(base)),
            key: "k".into(),
            client,
            limits: Limits::default(),
            tickets: Mutex::default(),
        };
        let has = |t: &str| {
            let mut h = HeaderMap::new();
            h.insert(ENV_AUTHORIZATION, format!("Bearer {t}").parse().unwrap());
            shared.has_ticket("a", &h)
        };
        shared.remember_ticket("a", "files=%2Fhome");
        shared.remember_ticket("a", "ticket=&files=%2Fhome");
        assert!(!has(""), "no ticket is not a ticket");
        shared.remember_ticket("a", "files=%2Fhome&ticket=v1%2Ba");
        assert!(has("v1+a"), "as the page decodes it");
        for i in 0..TICKETS_PER_SANDBOX {
            // The same one again takes no room.
            shared.remember_ticket("a", &format!("ticket=t{i}"));
            shared.remember_ticket("a", &format!("ticket=t{i}"));
        }
        assert!(!has("v1+a"));
        assert!(has("t0") && has(&format!("t{}", TICKETS_PER_SANDBOX - 1)));
    }

    #[tokio::test]
    async fn an_answer_does_not_act_on_the_viewers_origin() {
        let (base, _) = spacesd().await;
        let app = router(Arc::new(One(base)), "k".into());
        let r = req(&format!("/s/local:dev/{HEALTH}?x=1"));
        let r = with(r, "cookie", "cua_viewer_key=k");
        let r = app.oneshot(r).await.unwrap();
        assert_isolated(&r);
        for name in [
            "set-cookie",
            "location",
            "access-control-allow-origin",
            "access-control-expose-headers",
            "www-authenticate",
            "alt-svc",
            "link",
            "report-to",
            "x-hop",
        ] {
            assert!(!r.headers().contains_key(name), "{name}");
        }
        assert_eq!(body(r).await, format!("/prefix/{HEALTH}?x=1"));
    }

    /// A spacesd that answers every request with `answer`, then does nothing
    /// more and never closes.
    async fn silent(answer: &'static str) -> url::Url {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut held = Vec::new();
            loop {
                let (mut tcp, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(tcp.read_u8().await.unwrap());
                }
                tcp.write_all(answer.as_bytes()).await.unwrap();
                held.push(tcp);
            }
        });
        url::Url::parse(&base).unwrap()
    }

    const SWITCH: &str =
        "HTTP/1.1 101 Switching Protocols\r\nconnection: upgrade\r\nupgrade: websocket\r\n\r\n";

    fn short() -> Limits {
        Limits {
            connect: Duration::from_secs(1),
            upgrade: Duration::from_millis(300),
            stall: Duration::from_millis(300),
            drain: Duration::from_millis(300),
        }
    }

    /// A browser's `/media` WebSocket through the viewer to `base`, after
    /// the handshake's answer: its status line and the socket.
    async fn media_socket(base: url::Url) -> (String, tokio::net::TcpStream) {
        let app = router_with(Arc::new(One(base)), "k".into(), short());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut page = tokio::net::TcpStream::connect(addr).await.unwrap();
        let request = format!(
            "GET /s/local:dev/media HTTP/1.1\r\nhost: {addr}\r\ncookie: cua_viewer_key=k\r\n\
             connection: upgrade\r\nupgrade: websocket\r\n\r\n"
        );
        page.write_all(request.as_bytes()).await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let byte = tokio::time::timeout(Duration::from_secs(10), page.read_u8()).await;
            head.push(byte.expect("an answer").unwrap());
        }
        let head = String::from_utf8(head).unwrap();
        (head.lines().next().unwrap().to_owned(), page)
    }

    #[tokio::test]
    async fn a_media_socket_ends_when_only_the_page_ends_it() {
        let (status, mut page) = media_socket(silent(SWITCH).await).await;
        assert!(status.contains("101"), "{status}");
        page.shutdown().await.unwrap();
        // The spacesd never closes its side: the viewer does.
        let ended = tokio::time::timeout(Duration::from_secs(10), page.read(&mut [0; 1])).await;
        assert_eq!(ended.expect("the socket was left open").unwrap(), 0);
    }

    #[tokio::test]
    async fn a_media_socket_ends_when_the_spacesd_takes_nothing() {
        let (status, mut page) = media_socket(silent(SWITCH).await).await;
        assert!(status.contains("101"), "{status}");
        // More than the sockets between them hold.
        let block = vec![0u8; 1 << 20];
        let flood = async { while page.write_all(&block).await.is_ok() {} };
        tokio::time::timeout(Duration::from_secs(10), flood)
            .await
            .expect("a stalled socket was kept");
    }

    #[tokio::test]
    async fn a_handshake_nobody_answers_ends() {
        let (status, _) = media_socket(silent("").await).await;
        assert!(status.contains("504"), "{status}");
    }

    #[tokio::test]
    async fn an_unasked_protocol_switch_is_refused() {
        let app = router(Arc::new(One(silent(SWITCH).await)), "k".into());
        let r = req(&format!("/s/local:dev/{HEALTH}"));
        let r = with(r, "cookie", "cua_viewer_key=k");
        assert_eq!(status(&app, r).await, StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn an_ipv6_loopback_host_needs_no_port() {
        let (base, _) = spacesd().await;
        let app = router(Arc::new(One(base)), "k".into());
        for (host, expected) in [
            ("[::1]", StatusCode::UNAUTHORIZED),
            ("[::1]:9", StatusCode::UNAUTHORIZED),
            ("[::2]", StatusCode::MISDIRECTED_REQUEST),
            ("[::1].example.com", StatusCode::MISDIRECTED_REQUEST),
        ] {
            assert_eq!(status(&app, with(req("/"), "host", host)).await, expected);
        }
    }

    #[tokio::test]
    async fn the_media_socket_is_spliced_for_the_cookie() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let (base, _) = spacesd().await;
        let app = router(Arc::new(One(base)), "k".into());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let connect = async |cookie: &str| {
            let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
            let request = format!(
                "GET /s/local:dev/media?ticket=t HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\n\
                 Connection: Upgrade\r\nUpgrade: websocket\r\n{cookie}\r\n"
            );
            s.write_all(request.as_bytes()).await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(s.read_u8().await.unwrap());
            }
            (s, String::from_utf8(head).unwrap().to_ascii_lowercase())
        };
        let (_, head) = connect("").await;
        assert!(head.starts_with("http/1.1 401"), "{head}");
        let (mut s, head) = connect("Cookie: cua_viewer_key=k\r\n").await;
        assert!(head.starts_with("http/1.1 101"), "{head}");
        assert!(!head.contains("set-cookie"), "{head}");
        s.write_all(b"ping").await.unwrap();
        let mut echoed = [0u8; 4];
        s.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"ping");
    }

    #[tokio::test]
    async fn key_cookie_index_open_and_proxy() {
        // An upstream that echoes what it saw.
        let upstream = Router::new().route(
            "/{*p}",
            any(|uri: Uri, headers: HeaderMap| async move {
                format!(
                    "{} transport={} auth={} cookie={}",
                    uri,
                    headers
                        .get("x-transport")
                        .map(|v| v.to_str().unwrap())
                        .unwrap_or("-"),
                    headers
                        .get("x-cua-env-authorization")
                        .map(|v| v.to_str().unwrap())
                        .unwrap_or("-"),
                    headers.contains_key("cookie"),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let base = url::Url::parse(&format!("http://{addr}/prefix/")).unwrap();
        let app = router(Arc::new(One(base)), "k".into());

        assert_eq!(
            app.clone().oneshot(req("/")).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        let set = app.clone().oneshot(req("/?key=k")).await.unwrap();
        assert_eq!(set.status(), StatusCode::SEE_OTHER);
        assert!(
            set.headers()[header::SET_COOKIE]
                .to_str()
                .unwrap()
                .contains("HttpOnly")
        );
        let with_cookie = http::Request::get("/")
            .header(header::HOST, "localhost:9")
            .header(header::COOKIE, "cua_viewer_key=k")
            .body(Body::empty())
            .unwrap();
        let page = app.clone().oneshot(with_cookie).await.unwrap();
        let html = String::from_utf8(
            page.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(html.contains("/s/local%3Adev/open"), "{html}");

        let open = http::Request::get("/s/local:dev/open")
            .header(header::HOST, "127.0.0.1:9")
            .header(header::COOKIE, "cua_viewer_key=k")
            .body(Body::empty())
            .unwrap();
        let open = app.clone().oneshot(open).await.unwrap();
        assert_eq!(
            open.headers()[header::LOCATION],
            "/s/local%3Adev/viewer/#ticket=v1.a.b&files=%2Fhome%2Fcua"
        );

        let page = app
            .clone()
            .oneshot(req("/s/local:dev/viewer/"))
            .await
            .unwrap();
        assert_eq!(page.status(), StatusCode::OK);

        let call = http::Request::post("/s/local:dev/cua.env.v1.SystemService/Health?x=1")
            .header(header::HOST, "127.0.0.1:9")
            .header(header::COOKIE, "cua_viewer_key=k")
            .header("x-cua-env-authorization", "Bearer v1.a.b")
            .body(Body::empty())
            .unwrap();
        let echoed = app.clone().oneshot(call).await.unwrap();
        assert_isolated(&echoed);
        let text = String::from_utf8(
            echoed
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert_eq!(
            text,
            "/prefix/cua.env.v1.SystemService/Health?x=1 transport=gw auth=Bearer v1.a.b cookie=false"
        );

        let rebinding = http::Request::get("/s/local:dev/viewer/")
            .header(header::HOST, "evil.example")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.oneshot(rebinding).await.unwrap().status(),
            StatusCode::MISDIRECTED_REQUEST
        );
    }
}
