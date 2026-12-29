//! A small loopback HTTP reverse proxy.
//!
//! It backs two things that must look the same local and on a provider:
//!
//! - [`crate::Tunnel::forward`] on a provider sandbox without cua-spacesd:
//!   a loopback listener whose requests go to the port's service through the
//!   provider's URL with the provider's access headers attached, so any
//!   HTTP client (and WebSocket upgrades) reach the guest port with no
//!   credentials of its own. Web pages must not borrow those credentials, so
//!   this proxy answers [`Callers::Local`] only;
//! - local public URLs (the cua daemon's share proxy): a per-URL token in the
//!   path, checked (with its expiry) on every request before anything is
//!   forwarded to the sandbox's loopback port.
//!
//! Bodies stream in both directions (server-sent events and chunked MCP
//! responses pass through), and `Connection: upgrade` requests are spliced
//! end to end once the upstream answers `101`.

use crate::{Error, Result};
use bytes::Bytes;
use cua_spacesd_client::accept::{Listener, accept};
use http::{HeaderMap, HeaderName, HeaderValue, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::body::Incoming;
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::{TokioExecutor, TokioIo, TokioTimer},
};
use std::{future::Future, net::SocketAddr, pin::Pin, sync::Arc, time::Duration};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

/// How long a connection may take to send a request head, and how long it may
/// idle between requests, so that stalled clients do not hold sockets for good.
const HEAD_TIMEOUT: Duration = Duration::from_secs(60);

/// Where one proxied request goes.
#[derive(Clone, PartialEq, Eq)]
pub struct ProxyRoute {
    /// Upstream URL for this request, path and query included
    /// (`https://provider.example/sb-mcp/mcp?x=1`).
    pub url: String,
    /// Headers to set on the upstream request (credentials), replacing any
    /// the client sent under the same names.
    pub headers: Vec<(String, String)>,
}

/// Hand-written so that the credentials in the headers never reach a log or an
/// error text: only the header names are shown.
impl std::fmt::Debug for ProxyRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Every field is named, so a new one is decided here.
        let Self { url, headers } = self;
        f.debug_struct("ProxyRoute")
            .field("url", url)
            .field(
                "headers",
                &headers.iter().map(|(k, _)| k).collect::<Vec<_>>(),
            )
            .finish()
    }
}

/// The answer of a [`ProxyRouter`] for a request path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RouteDecision {
    /// Forward.
    Forward(ProxyRoute),
    /// Refuse with this status and message (401 for a bad token, 404 for an
    /// unknown path, 410 for an expired URL).
    Refuse(u16, String),
}

/// Boxed future of a [`ProxyRouter`].
pub type RouteFuture = Pin<Box<dyn Future<Output = RouteDecision> + Send>>;

/// Maps an incoming `path?query` to an upstream.
pub trait ProxyRouter: Send + Sync + 'static {
    /// Decides where `path_and_query` goes.
    fn route(&self, path_and_query: &str) -> RouteFuture;
}

impl<F> ProxyRouter for F
where
    F: Fn(&str) -> RouteFuture + Send + Sync + 'static,
{
    fn route(&self, path_and_query: &str) -> RouteFuture {
        self(path_and_query)
    }
}

/// Whose requests an [`HttpProxy`] answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Callers {
    /// Programs on this computer, and the pages the proxy itself serves. For
    /// a proxy that adds credentials: a loopback port authenticates nobody,
    /// because any web page open in a browser can send requests to it.
    ///
    /// - `Host` must be `localhost`, `127.0.0.1` or `[::1]`, with or without
    ///   a port. A page whose name was made to resolve to 127.0.0.1 (DNS
    ///   rebinding) still sends its own name there.
    /// - `Origin`, which browsers add to cross-origin requests, POSTs and
    ///   WebSockets, must be the proxy's own. HTTP clients and SDKs send
    ///   none. A web app opened through the forward sends the forward's own
    ///   origin (`http://127.0.0.1:<port>`) and keeps working; every other
    ///   origin is refused, other loopback ports included.
    /// - What a page only loads (an image, a script) has no `Origin`.
    ///   Browsers say in `Sec-Fetch-Site` that another site's page asked for
    ///   it: refused too, unless it is a navigation (a link to the forward).
    /// - A reverse proxy on this computer (the share gateway) names the
    ///   address its visitor used in `X-Forwarded-Host`, so that origin
    ///   counts as the proxy's own too. A page cannot use this: a browser
    ///   sends that header cross-origin only after a preflight, which has the
    ///   page's `Origin` and is refused.
    Local,
    /// Anyone the [`ProxyRouter`] lets through: it checks a credential in the
    /// request itself (a share's token), and the proxy adds none.
    RouterChecked,
}

impl Callers {
    /// Why a request is refused, if it is.
    fn refusal(self, uri: &http::Uri, headers: &HeaderMap) -> Option<&'static str> {
        if self == Callers::RouterChecked {
            return None;
        }
        let Some(host) = only(headers, header::HOST).filter(|h| is_loopback_host(h)) else {
            return Some("the Host header must name localhost, 127.0.0.1 or [::1]");
        };
        // An absolute request target overrides Host.
        if uri
            .authority()
            .is_some_and(|a| !is_loopback_host(a.as_str()))
        {
            return Some("the request target must name localhost, 127.0.0.1 or [::1]");
        }
        const OTHER_PAGE: &str = "requests from other web pages are refused";
        if !headers.contains_key(header::ORIGIN) {
            let says = |name: &'static str, values: &[&str]| {
                headers
                    .get_all(name)
                    .iter()
                    .any(|v| values.iter().any(|want| v.as_bytes() == want.as_bytes()))
            };
            // The gateway's visitors come from the gateway's site.
            let loaded_by_another = !headers.contains_key("x-forwarded-host")
                && says("sec-fetch-site", &["cross-site", "same-site"])
                && !says("sec-fetch-mode", &["navigate"]);
            return loaded_by_another.then_some(OTHER_PAGE);
        }
        let own = only(headers, header::ORIGIN)
            .and_then(|o| o.split_once("://"))
            .is_some_and(|(scheme, authority)| {
                scheme == "http" && authority.eq_ignore_ascii_case(host)
                    || matches!(scheme, "http" | "https")
                        && only(headers, HeaderName::from_static("x-forwarded-host"))
                            .is_some_and(|h| authority.eq_ignore_ascii_case(h))
            });
        (!own).then_some(OTHER_PAGE)
    }
}

/// The value of header `name` when it is sent exactly once.
fn only(headers: &HeaderMap, name: HeaderName) -> Option<&str> {
    let mut values = headers.get_all(name).iter();
    match (values.next(), values.next()) {
        (Some(v), None) => v.to_str().ok(),
        _ => None,
    }
}

/// Whether `authority` is `localhost`, `127.0.0.1` or `[::1]`, with or
/// without a port.
fn is_loopback_host(authority: &str) -> bool {
    ["localhost", "127.0.0.1", "[::1]"].iter().any(|name| {
        let Some((host, rest)) = authority.split_at_checked(name.len()) else {
            return false;
        };
        let port_ok = rest.is_empty()
            || rest
                .strip_prefix(':')
                .is_some_and(|p| p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok());
        host.eq_ignore_ascii_case(name) && port_ok
    })
}

/// Body type of proxied responses.
pub type ProxyBody = BoxBody<Bytes, hyper::Error>;
type Https = hyper_rustls::HttpsConnector<HttpConnector>;

/// A running proxy. Dropping it (or [`HttpProxy::close`]) stops the
/// listener. Requests in flight (and spliced upgrades) finish on their own;
/// a connection kept alive gets no further request through.
#[derive(Debug)]
pub struct HttpProxy {
    local_addr: SocketAddr,
    task: Option<tokio::task::JoinHandle<()>>,
    /// Tells the open connections that the proxy is closed.
    closed: CancellationToken,
}

impl HttpProxy {
    /// Binds `bind` (use a loopback address) and serves `router` to
    /// `callers`.
    pub async fn start(
        bind: SocketAddr,
        callers: Callers,
        router: Arc<dyn ProxyRouter>,
    ) -> Result<Self> {
        let listener = TcpListener::bind(bind).await?;
        let local_addr = listener.local_addr()?;
        let closed = CancellationToken::new();
        let task = tokio::spawn(serve(listener, callers, router, closed.clone()));
        Ok(Self {
            local_addr,
            task: Some(task),
            closed,
        })
    }

    /// Whether the proxy still accepts connections. `false` once its task
    /// ended, for example with the Tokio runtime that started it.
    pub fn is_running(&self) -> bool {
        self.task.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// The loopback address accepting connections.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// `http://<local_addr>`.
    pub fn url(&self) -> String {
        format!("http://{}", self.local_addr)
    }

    /// Stops accepting connections and requests.
    pub fn close(self) {}
}

impl Drop for HttpProxy {
    fn drop(&mut self) {
        self.closed.cancel();
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }
}

/// Serves the connections of `listener` until the task is aborted, and their
/// requests until `closed`.
async fn serve<L>(
    listener: L,
    callers: Callers,
    router: Arc<dyn ProxyRouter>,
    closed: CancellationToken,
) where
    L: Listener<Conn = TcpStream> + Sync,
{
    let client = client();
    loop {
        let stream = accept(&listener, "local HTTP proxy").await;
        let (router, client) = (router.clone(), client.clone());
        let closed = closed.clone();
        tokio::spawn(async move {
            let gate = closed.clone();
            let svc = hyper::service::service_fn(move |req: Request<Incoming>| {
                let (router, client) = (router.clone(), client.clone());
                // A connection that has sent nothing yet survives the graceful
                // shutdown below with one request to go.
                let refused = gate.is_cancelled();
                async move {
                    Ok::<_, std::convert::Infallible>(if refused {
                        plain(503, "this proxy is closed".into())
                    } else {
                        handle(req, callers, &*router, &client).await
                    })
                }
            });
            let conn = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(HEAD_TIMEOUT)
                .serve_connection(TokioIo::new(stream), svc)
                .with_upgrades();
            tokio::pin!(conn);
            tokio::select! {
                _ = conn.as_mut() => {}
                () = closed.cancelled() => {
                    conn.as_mut().graceful_shutdown();
                    let _ = conn.await;
                }
            }
        });
    }
}

fn client() -> Client<Https, ProxyBody> {
    cua_spacesd_client::transport::ensure_crypto_provider();
    let mut http = HttpConnector::new();
    http.enforce_http(false);
    http.set_connect_timeout(Some(Duration::from_secs(10)));
    // HTTP/1.1 only: upgrades (WebSocket) are an HTTP/1.1 mechanism.
    let https = hyper_rustls::HttpsConnectorBuilder::new()
        .with_webpki_roots()
        .https_or_http()
        .enable_http1()
        .wrap_connector(http);
    Client::builder(TokioExecutor::new()).build(https)
}

fn is_upgrade(headers: &HeaderMap) -> bool {
    headers.contains_key(header::UPGRADE)
        && headers
            .get_all(header::CONNECTION)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .any(|t| t.trim().eq_ignore_ascii_case("upgrade"))
}

/// Copies end-to-end headers (the same rule as [`crate::http::open`]:
/// hop-by-hop headers and those a `Connection` header names are dropped);
/// keeps `connection: upgrade` + `upgrade` for an upgrade.
fn forward_headers(from: &HeaderMap, upgrade: bool) -> HeaderMap {
    let listed: Vec<String> = from
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| t != "upgrade")
        .collect();
    let mut out = HeaderMap::new();
    for (k, v) in from {
        let name = k.as_str();
        if name == "upgrade" {
            if upgrade {
                out.append(k.clone(), v.clone());
            }
            continue;
        }
        if crate::http::is_hop_by_hop(name) && name != "content-length"
            || listed.iter().any(|l| l == name)
        {
            continue;
        }
        out.append(k.clone(), v.clone());
    }
    if upgrade {
        out.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
    }
    out
}

fn plain(status: u16, msg: String) -> Response<ProxyBody> {
    let mut r = Response::new(
        Full::new(Bytes::from(msg))
            .map_err(|never| match never {})
            .boxed(),
    );
    *r.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    r
}

async fn handle(
    req: Request<Incoming>,
    callers: Callers,
    router: &dyn ProxyRouter,
    client: &Client<Https, ProxyBody>,
) -> Response<ProxyBody> {
    if let Some(reason) = callers.refusal(req.uri(), req.headers()) {
        tracing::debug!(reason, "local HTTP proxy refused a request");
        return plain(403, reason.into());
    }
    let pq = req
        .uri()
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| "/".into());
    let route = match router.route(&pq).await {
        RouteDecision::Forward(r) => r,
        RouteDecision::Refuse(status, msg) => return plain(status, msg),
    };
    forward_with(req, route, client).await
}

/// Forwards requests to HTTP upstreams, streaming both bodies and splicing
/// `Connection: upgrade` (WebSocket) after the upstream answers `101`. Hosts
/// that route requests themselves (the cua daemon's share gateway) use this
/// instead of [`HttpProxy`].
#[derive(Clone)]
pub struct Forwarder {
    client: Client<Https, ProxyBody>,
}

impl Default for Forwarder {
    fn default() -> Self {
        Self::new()
    }
}

impl Forwarder {
    /// A forwarder with its own connection pool.
    pub fn new() -> Self {
        Self { client: client() }
    }

    /// Sends `req` to `route.url` with `route.headers` set, answering the
    /// upstream's response (or a 502 with the reason).
    pub async fn forward(&self, req: Request<Incoming>, route: ProxyRoute) -> Response<ProxyBody> {
        forward_with(req, route, &self.client).await
    }
}

/// A plain-text response with `status`.
pub fn text_response(status: u16, msg: impl Into<String>) -> Response<ProxyBody> {
    plain(status, msg.into())
}

async fn forward_with(
    mut req: Request<Incoming>,
    route: ProxyRoute,
    client: &Client<Https, ProxyBody>,
) -> Response<ProxyBody> {
    let upgrade = is_upgrade(req.headers());
    let mut headers = forward_headers(req.headers(), upgrade);
    for (k, v) in &route.headers {
        match (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            (Ok(k), Ok(v)) => {
                headers.insert(k, v);
            }
            _ => return plain(500, format!("bad proxy header {k}")),
        }
    }
    let client_upgrade = upgrade.then(|| hyper::upgrade::on(&mut req));
    let (parts, body) = req.into_parts();
    let mut up = Request::builder().method(parts.method).uri(&route.url);
    if let Some(h) = up.headers_mut() {
        *h = headers;
    }
    let up = match up.body(body.boxed()) {
        Ok(r) => r,
        Err(e) => return plain(502, format!("bad upstream request: {e}")),
    };
    let mut resp = match client.request(up).await {
        Ok(r) => r,
        Err(e) => return plain(502, format!("upstream unreachable: {e}")),
    };
    if resp.status() == StatusCode::SWITCHING_PROTOCOLS {
        let Some(client_upgrade) = client_upgrade else {
            // Passed on, the client would read what follows as another protocol.
            return plain(
                502,
                "upstream switched protocols without being asked".into(),
            );
        };
        let upstream_upgrade = hyper::upgrade::on(&mut resp);
        tokio::spawn(async move {
            if let (Ok(a), Ok(b)) = (client_upgrade.await, upstream_upgrade.await) {
                let (mut a, mut b) = (TokioIo::new(a), TokioIo::new(b));
                let _ = tokio::io::copy_bidirectional(&mut a, &mut b).await;
            }
        });
        let (parts, _) = resp.into_parts();
        return Response::from_parts(
            parts,
            http_body_util::Empty::new()
                .map_err(|never| match never {})
                .boxed(),
        );
    }
    let (mut parts, body) = resp.into_parts();
    parts.headers = forward_headers(&parts.headers, false);
    Response::from_parts(parts, body.boxed())
}

/// Joins an upstream base URL and a request `path?query`.
pub fn join_url(base: &str, path_and_query: &str) -> String {
    let base = base.trim_end_matches('/');
    if path_and_query.is_empty() || path_and_query == "/" {
        format!("{base}/")
    } else if path_and_query.starts_with('/') {
        format!("{base}{path_and_query}")
    } else {
        format!("{base}/{path_and_query}")
    }
}

/// A proxy to one upstream base URL that adds fixed headers (credentials) to
/// the requests of [`Callers::Local`].
pub async fn forward_to(base: String, headers: Vec<(String, String)>) -> Result<HttpProxy> {
    let router = move |pq: &str| -> RouteFuture {
        let r = RouteDecision::Forward(ProxyRoute {
            url: join_url(&base, pq),
            headers: headers.clone(),
        });
        Box::pin(async move { r })
    };
    HttpProxy::start(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        Callers::Local,
        Arc::new(router),
    )
    .await
}

/// Validates that `url` is a plain-HTTP loopback URL (what a local public
/// URL may point at).
pub fn require_loopback_http(url: &str) -> Result<()> {
    let u = url::Url::parse(url).map_err(|e| Error::InvalidArgument(format!("{url}: {e}")))?;
    let loopback = match u.host() {
        Some(url::Host::Ipv4(a)) => a.is_loopback(),
        Some(url::Host::Ipv6(a)) => a.is_loopback(),
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        None => false,
    };
    if u.scheme() != "http" || !loopback {
        return Err(Error::InvalidArgument(format!(
            "a local public URL must point at a loopback http:// address, not {url}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_route_is_shown_without_its_credentials() {
        let shown = format!(
            "{:?}",
            RouteDecision::Forward(ProxyRoute {
                url: "https://p.example/mcp".into(),
                headers: vec![("authorization".into(), "Bearer s3cret".into())],
            })
        );
        assert!(shown.contains("authorization"), "{shown}");
        assert!(!shown.contains("s3cret"), "{shown}");
    }
    use cua_spacesd_client::accept::FailFirst;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Answers each request with its method, path and `x-test`/`authorization`
    /// headers; `/ws` upgrades and echoes bytes.
    async fn upstream() -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((s, _)) = l.accept().await {
                tokio::spawn(async move {
                    let svc = hyper::service::service_fn(|mut req: Request<Incoming>| async move {
                        if req.uri().path() == "/ws" {
                            let on = hyper::upgrade::on(&mut req);
                            tokio::spawn(async move {
                                if let Ok(u) = on.await {
                                    let mut io = TokioIo::new(u);
                                    let mut buf = [0u8; 64];
                                    // Bounded: one echo.
                                    if let Ok(n) = io.read(&mut buf).await {
                                        let _ = io.write_all(&buf[..n]).await;
                                    }
                                }
                            });
                            let mut r = Response::new(Full::new(Bytes::new()));
                            *r.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
                            r.headers_mut()
                                .insert(header::UPGRADE, HeaderValue::from_static("echo"));
                            r.headers_mut()
                                .insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
                            return Ok::<_, std::convert::Infallible>(r);
                        }
                        let h = |n: &str| {
                            req.headers()
                                .get(n)
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("-")
                                .to_string()
                        };
                        let line = format!(
                            "{} {} x-test={} auth={}",
                            req.method(),
                            req.uri(),
                            h("x-test"),
                            h("authorization")
                        );
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        let text = format!("{line} body={}", String::from_utf8_lossy(&body));
                        Ok(Response::new(Full::new(Bytes::from(text))))
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(s), svc)
                        .with_upgrades()
                        .await;
                });
            }
        });
        addr
    }

    async fn raw(addr: SocketAddr, req: &str) -> String {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut out)).await;
        String::from_utf8_lossy(&out).into_owned()
    }

    #[tokio::test]
    async fn forwards_path_body_and_headers_and_injects_credentials() {
        let up = upstream().await;
        let p = forward_to(
            format!("http://{up}/base"),
            vec![("authorization".into(), "Bearer token".into())],
        )
        .await
        .unwrap();
        let r = raw(
            p.local_addr(),
            "POST /mcp?x=1 HTTP/1.1\r\nhost: 127.0.0.1\r\nx-test: yes\r\nauthorization: Bearer mine\r\n\
             content-length: 5\r\nconnection: close\r\n\r\nhello",
        )
        .await;
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        assert!(
            r.contains("POST /base/mcp?x=1 x-test=yes auth=Bearer token body=hello"),
            "{r}"
        );
    }

    #[tokio::test]
    async fn upgrades_are_spliced() {
        let up = upstream().await;
        let p = forward_to(format!("http://{up}"), vec![]).await.unwrap();
        let mut s = tokio::net::TcpStream::connect(p.local_addr())
            .await
            .unwrap();
        s.write_all(
            b"GET /ws HTTP/1.1\r\nhost: localhost\r\nconnection: upgrade\r\nupgrade: echo\r\n\r\n",
        )
        .await
        .unwrap();
        let mut buf = vec![0u8; 1024];
        let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        let head = String::from_utf8_lossy(&buf[..n]).to_string();
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        s.write_all(b"ping").await.unwrap();
        let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf[..n], b"ping");
    }

    /// One keep-alive request on `s`; what came back within 5 s.
    async fn keep_alive_get(s: &mut TcpStream) -> String {
        let _ = s
            .write_all(b"GET /x HTTP/1.1\r\nhost: localhost\r\n\r\n")
            .await;
        let mut buf = vec![0u8; 4096];
        match tokio::time::timeout(Duration::from_secs(5), s.read(&mut buf)).await {
            Ok(Ok(n)) => String::from_utf8_lossy(&buf[..n]).into_owned(),
            _ => String::new(),
        }
    }

    #[tokio::test]
    async fn a_closed_proxy_lends_its_token_to_no_open_connection() {
        let p = with_token().await;
        let mut used = TcpStream::connect(p.local_addr()).await.unwrap();
        let first = keep_alive_get(&mut used).await;
        assert!(first.contains("auth=Bearer token"), "{first}");
        // Accepted, but nothing sent on it before the close.
        let mut fresh = TcpStream::connect(p.local_addr()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        p.close();
        tokio::time::sleep(Duration::from_millis(200)).await;
        for s in [&mut used, &mut fresh] {
            let r = keep_alive_get(s).await;
            assert!(!r.contains("auth=Bearer token"), "{r}");
        }
    }

    #[tokio::test]
    async fn a_request_in_flight_finishes_after_the_close() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up = l.local_addr().unwrap();
        let p = forward_to(format!("http://{up}"), vec![]).await.unwrap();
        let mut s = TcpStream::connect(p.local_addr()).await.unwrap();
        s.write_all(b"GET /x HTTP/1.1\r\nhost: localhost\r\n\r\n")
            .await
            .unwrap();
        let (mut at_upstream, _) = l.accept().await.unwrap();
        let mut head = [0u8; 1024];
        assert!(at_upstream.read(&mut head).await.unwrap() > 0);
        p.close();
        tokio::time::sleep(Duration::from_millis(100)).await;
        at_upstream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 4\r\n\r\ndone")
            .await
            .unwrap();
        let mut out = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut out))
            .await
            .expect("the connection closes after the response")
            .unwrap();
        assert!(out.ends_with(b"done"), "{}", String::from_utf8_lossy(&out));
    }

    /// Time is simulated: it moves on when everything here waits.
    #[tokio::test(start_paused = true)]
    async fn a_client_that_never_finishes_its_request_is_hung_up_on() {
        let p = forward_to("http://127.0.0.1:1".into(), vec![])
            .await
            .unwrap();
        let mut s = TcpStream::connect(p.local_addr()).await.unwrap();
        s.write_all(b"GET / HTTP/1.1\r\nhost: local").await.unwrap();
        // The simulated clock does not wait for the sockets, which are real:
        // real time between the tries lets what they carry arrive.
        let mut buf = [0u8; 256];
        for _ in 0..500 {
            match tokio::time::timeout(Duration::from_secs(600), s.read(&mut buf)).await {
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
                // An answer before the close.
                Ok(Ok(n)) if n > 0 => {}
                // Closed, or reset for the request it left unread.
                Ok(_) => return,
            }
        }
        panic!("the stalled connection is not closed");
    }

    #[tokio::test]
    async fn a_101_nobody_asked_for_is_a_bad_gateway() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up = l.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut head = [0u8; 1024];
            let _ = s.read(&mut head).await;
            let _ = s
                .write_all(
                    b"HTTP/1.1 101 Switching Protocols\r\nconnection: upgrade\r\n\
                      upgrade: echo\r\n\r\n",
                )
                .await;
            // Open until the proxy lets go.
            let _ = s.read(&mut head).await;
        });
        let p = forward_to(format!("http://{up}"), vec![]).await.unwrap();
        let mut s = TcpStream::connect(p.local_addr()).await.unwrap();
        let r = keep_alive_get(&mut s).await;
        assert!(r.starts_with("HTTP/1.1 502"), "{r}");
    }

    #[tokio::test]
    async fn refusals_and_unreachable_upstreams() {
        let router = |pq: &str| -> RouteFuture {
            let d = if pq.starts_with("/ok") {
                RouteDecision::Forward(ProxyRoute {
                    url: "http://127.0.0.1:1/".into(),
                    headers: vec![],
                })
            } else {
                RouteDecision::Refuse(401, "bad token".into())
            };
            Box::pin(async move { d })
        };
        let p = HttpProxy::start(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            Callers::RouterChecked,
            Arc::new(router),
        )
        .await
        .unwrap();
        let r = raw(
            p.local_addr(),
            "GET /nope HTTP/1.1\r\nhost: a\r\nconnection: close\r\n\r\n",
        )
        .await;
        assert!(
            r.starts_with("HTTP/1.1 401") && r.ends_with("bad token"),
            "{r}"
        );
        let r = raw(
            p.local_addr(),
            "GET /ok HTTP/1.1\r\nhost: a\r\nconnection: close\r\n\r\n",
        )
        .await;
        assert!(r.starts_with("HTTP/1.1 502"), "{r}");
    }

    /// The status of `GET /` with `headers` through a proxy that adds a
    /// token, and whether the request reached the upstream.
    async fn ask(p: &HttpProxy, target: &str, headers: &[(&str, &str)]) -> (u16, bool) {
        let mut req = format!("GET {target} HTTP/1.1\r\nconnection: close\r\n");
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        let r = raw(p.local_addr(), &format!("{req}\r\n")).await;
        let status = r.split(' ').nth(1).and_then(|s| s.parse().ok());
        (status.unwrap_or(0), r.contains("auth=Bearer token"))
    }

    async fn with_token() -> HttpProxy {
        let up = upstream().await;
        forward_to(
            format!("http://{up}"),
            vec![("authorization".into(), "Bearer token".into())],
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn the_token_is_lent_to_loopback_hosts_only() {
        let p = with_token().await;
        let port = p.local_addr().port();
        for ok in [
            "localhost".to_string(),
            "LocalHost".into(),
            "127.0.0.1".into(),
            "[::1]".into(),
            format!("localhost:{port}"),
            format!("127.0.0.1:{port}"),
            format!("[::1]:{port}"),
        ] {
            assert_eq!(ask(&p, "/", &[("host", &ok)]).await, (200, true), "{ok}");
        }
        for bad in [
            "",
            "attacker.example",
            &format!("attacker.example:{port}"),
            "localhost.attacker.example",
            "127.0.0.1.attacker.example",
            "localhost@attacker.example",
            "0.0.0.0",
            "127.0.0.2",
            "10.0.0.5",
            "::1",
            "[::2]",
            "localhost:",
            "localhost:+80",
            "localhost:99999",
        ] {
            assert_eq!(ask(&p, "/", &[("host", bad)]).await, (403, false), "{bad}");
        }
        // No Host, two of them, and a request target that overrides it.
        assert_eq!(ask(&p, "/", &[]).await, (403, false));
        let two = [("host", "localhost"), ("host", "attacker.example")];
        assert_eq!(ask(&p, "/", &two).await, (403, false));
        let target = "http://attacker.example/";
        assert_eq!(
            ask(&p, target, &[("host", "localhost")]).await,
            (403, false)
        );
    }

    #[tokio::test]
    async fn the_token_is_not_lent_to_other_web_pages() {
        let p = with_token().await;
        let host = p.local_addr().to_string();
        let own = format!("http://{host}");
        // The forwarded web app itself.
        let same = [("host", host.as_str()), ("origin", &own)];
        assert_eq!(ask(&p, "/", &same).await, (200, true));
        for bad in [
            "https://attacker.example",
            "http://localhost.attacker.example",
            "null",
            "",
            // Another local server's page, and this port under another name.
            "http://127.0.0.1:1",
            &format!("http://localhost:{}", p.local_addr().port()),
            &format!("https://{host}"),
            &format!("{own}/"),
            &format!("{own}@attacker.example"),
            "chrome-extension://abc",
        ] {
            let h = [("host", host.as_str()), ("origin", bad)];
            assert_eq!(ask(&p, "/", &h).await, (403, false), "{bad}");
        }
        let two = [
            ("host", host.as_str()),
            ("origin", &own),
            ("origin", "https://attacker.example"),
        ];
        assert_eq!(ask(&p, "/", &two).await, (403, false));
        // A rebound page is its own origin; its Host gives it away.
        let rebound = [
            ("host", "attacker.example"),
            ("origin", "http://attacker.example"),
        ];
        assert_eq!(ask(&p, "/", &rebound).await, (403, false));
    }

    /// Images, scripts and the like of another page carry no `Origin`.
    #[tokio::test]
    async fn the_token_is_not_lent_to_what_another_page_loads() {
        let p = with_token().await;
        let host = p.local_addr().to_string();
        for (site, mode, lent) in [
            ("cross-site", "no-cors", false),
            ("same-site", "no-cors", false),
            // The forwarded app's own, a typed address and a followed link.
            ("same-origin", "no-cors", true),
            ("none", "navigate", true),
            ("cross-site", "navigate", true),
        ] {
            let h = [
                ("host", host.as_str()),
                ("sec-fetch-site", site),
                ("sec-fetch-mode", mode),
            ];
            let want = if lent { (200, true) } else { (403, false) };
            assert_eq!(ask(&p, "/", &h).await, want, "{site} {mode}");
        }
        // The share gateway's visitors come from its site.
        let shared = [
            ("host", host.as_str()),
            ("x-forwarded-host", "app.example"),
            ("sec-fetch-site", "cross-site"),
            ("sec-fetch-mode", "no-cors"),
        ];
        assert_eq!(ask(&p, "/", &shared).await, (200, true));
    }

    /// What the share gateway sends for a visitor of a shared web app.
    #[tokio::test]
    async fn a_local_reverse_proxy_vouches_for_its_visitors_origin() {
        let p = with_token().await;
        let host = p.local_addr().to_string();
        let ask_with = async |origin: &str, forwarded: &str| {
            let h = [
                ("host", host.as_str()),
                ("origin", origin),
                ("x-forwarded-host", forwarded),
            ];
            ask(&p, "/", &h).await
        };
        let public = "app.share.example";
        assert_eq!(
            ask_with("https://app.share.example", public).await,
            (200, true)
        );
        assert_eq!(
            ask_with("https://attacker.example", public).await,
            (403, false)
        );
        // Host is still checked.
        let rebound = [
            ("host", "attacker.example"),
            ("origin", "http://attacker.example"),
            ("x-forwarded-host", "attacker.example"),
        ];
        assert_eq!(ask(&p, "/", &rebound).await, (403, false));
    }

    #[tokio::test]
    async fn web_pages_get_no_preflight_and_no_websocket() {
        let p = with_token().await;
        let host = p.local_addr();
        for request in [
            format!(
                "OPTIONS / HTTP/1.1\r\nhost: {host}\r\norigin: https://attacker.example\r\n\
                 access-control-request-method: POST\r\n\
                 access-control-request-headers: x-forwarded-host\r\nconnection: close\r\n\r\n"
            ),
            format!(
                "GET /ws HTTP/1.1\r\nhost: {host}\r\norigin: https://attacker.example\r\n\
                 connection: upgrade, close\r\nupgrade: echo\r\n\r\n"
            ),
        ] {
            let r = raw(host, &request).await;
            assert!(r.starts_with("HTTP/1.1 403"), "{r}");
            assert!(!r.to_lowercase().contains("access-control-allow"), "{r}");
        }
    }

    #[tokio::test]
    async fn failed_accepts_do_not_stop_the_proxy() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let l = FailFirst::new(
            l,
            [
                std::io::ErrorKind::ConnectionAborted.into(),
                std::io::Error::other("too many open files"),
            ],
        );
        let router = |_: &str| -> RouteFuture {
            Box::pin(async { RouteDecision::Refuse(404, "alive".into()) })
        };
        let task = tokio::spawn(serve(
            l,
            Callers::RouterChecked,
            Arc::new(router),
            CancellationToken::new(),
        ));
        for _ in 0..2 {
            let r = raw(
                addr,
                "GET / HTTP/1.1\r\nhost: a\r\nconnection: close\r\n\r\n",
            )
            .await;
            assert!(r.ends_with("alive"), "{r}");
        }
        task.abort();
    }

    #[test]
    fn urls() {
        assert_eq!(join_url("http://h/a/", "/b?c"), "http://h/a/b?c");
        assert_eq!(join_url("http://h/a", "/"), "http://h/a/");
        assert!(require_loopback_http("http://127.0.0.1:5/").is_ok());
        assert!(require_loopback_http("http://localhost:5/").is_ok());
        assert!(require_loopback_http("https://127.0.0.1:5/").is_err());
        assert!(require_loopback_http("http://10.0.0.1:5/").is_err());
    }
}
