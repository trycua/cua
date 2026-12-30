//! The share gateway: checks one request against the share records and
//! serves it from disk or forwards it to the port.
//!
//! Requests arrive over a Unix socket (mode 0600, in a 0700 directory) from
//! the host's cua-spacesd, which the relay's routing and sign-in sit in
//! front of. The paths are:
//!
//! - `/share/<id>/...`: a private or team share; needs a verified
//!   [`Caller`] in the [`CALLER_HEADER`] header;
//! - `/share/pub/<token>/...`: a public share; the token is the credential.
//!
//! Anything else is a 404. Every refusal says no more than it must (a wrong
//! id and a stopped share look the same), and unknown paths share one rate
//! limit so a guesser is throttled before it can make a dent in 160 bits.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use http::{HeaderValue, Request, Response, StatusCode, header};
use http_body_util::BodyExt as _;
use hyper::body::Incoming;

#[cfg(unix)]
use cua_sandbox_core::cua_spacesd_client::accept::accept;
use cua_sandbox_core::proxy::{Forwarder, ProxyRoute};

use crate::GwBody;
use crate::access::{CALLER_HEADER, Caller, Verdict, decide};
use crate::files::{Root, text};
use crate::lease::{Conn, Leased, Leases};
use crate::limiter::RateLimiter;
use crate::model::{ID_LEN, Share, TOKEN_LEN, Target, now_ms};
use crate::store::ShareStore;

/// Where every share event is recorded (the daemon's hash-chained log).
pub trait AuditSink: Send + Sync {
    /// One line: who did `action` to which share, and a short detail (never
    /// a token, a path's contents or a request body).
    fn record(&self, principal: &str, action: &str, handle: &str, detail: &str);
}

/// Resolves a Space port to a loopback `http://` base (the daemon keeps the
/// port forward open for as long as the share lives).
pub trait UpstreamResolver: Send + Sync {
    /// The base URL of `space`'s `port`, or why it is not reachable.
    fn resolve_space<'a>(
        &'a self,
        space: &'a str,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<String, String>> + Send + 'a>>;
}

/// Limits and intervals.
#[derive(Clone, Debug)]
pub struct GatewayConfig {
    /// Requests a second one public share serves.
    pub public_rps: f64,
    /// Burst of one public share.
    pub public_burst: f64,
    /// Requests and connections one public share serves at once. Those that
    /// last (a download, an event stream, a WebSocket) each hold files open
    /// here and in the app, which the request rate does not limit.
    pub public_open: usize,
    /// Requests a second for ids and tokens that match no share.
    pub unknown_rps: f64,
    /// Burst for ids and tokens that match no share.
    pub unknown_burst: f64,
    /// How often one account's opens of one share are logged again.
    pub open_log_interval: Duration,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            public_rps: 30.0,
            public_burst: 120.0,
            public_open: 256,
            unknown_rps: 5.0,
            unknown_burst: 20.0,
            open_log_interval: Duration::from_secs(300),
        }
    }
}

/// The gateway.
pub struct Gateway {
    store: Arc<ShareStore>,
    resolver: Arc<dyn UpstreamResolver>,
    audit: Arc<dyn AuditSink>,
    forwarder: Forwarder,
    cfg: GatewayConfig,
    public_limit: RateLimiter,
    unknown_limit: RateLimiter,
    leases: Leases,
    opened: Mutex<HashMap<(String, String, String), Instant>>,
}

enum Route<'a> {
    Private { id: &'a str, rest: &'a str },
    Public { token: &'a str, rest: &'a str },
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Splits `/share/<id>/rest` and `/share/pub/<token>/rest`. `rest` keeps its
/// leading `/` and the query.
fn parse_route(path_and_query: &str) -> Option<Route<'_>> {
    let r = path_and_query.strip_prefix("/share/")?;
    let (first, tail) = split_seg(r);
    if first == "pub" {
        let tail = tail.strip_prefix('/')?;
        let (token, rest) = split_seg(tail);
        return is_hex(token, TOKEN_LEN).then_some(Route::Public { token, rest });
    }
    is_hex(first, ID_LEN).then_some(Route::Private {
        id: first,
        rest: tail,
    })
}

/// `seg` up to the first `/` or `?`, and the rest (`/` when nothing is left).
fn split_seg(s: &str) -> (&str, &str) {
    match s.find(['/', '?']) {
        Some(i) if s.as_bytes()[i] == b'?' => (&s[..i], &s[i..]),
        Some(i) => (&s[..i], &s[i..]),
        None => (s, "/"),
    }
}

fn parse_caller(req_headers: &http::HeaderMap) -> std::result::Result<Option<Caller>, ()> {
    let Some(v) = req_headers.get(CALLER_HEADER) else {
        return Ok(None);
    };
    let s = v.to_str().map_err(|_| ())?;
    serde_json::from_str::<Caller>(s).map(Some).map_err(|_| ())
}

fn short(token: &str) -> &str {
    &token[..token.len().min(6)]
}

impl Gateway {
    /// A gateway over `store`.
    pub fn new(
        store: Arc<ShareStore>,
        resolver: Arc<dyn UpstreamResolver>,
        audit: Arc<dyn AuditSink>,
        cfg: GatewayConfig,
    ) -> Self {
        Self {
            public_limit: RateLimiter::new(cfg.public_rps, cfg.public_burst),
            unknown_limit: RateLimiter::new(cfg.unknown_rps, cfg.unknown_burst),
            store,
            resolver,
            audit,
            forwarder: Forwarder::new(),
            cfg,
            leases: Leases::default(),
            opened: Mutex::new(HashMap::new()),
        }
    }

    fn throttled(wait: Duration) -> Response<GwBody> {
        let mut r = text(
            StatusCode::TOO_MANY_REQUESTS,
            "too many requests; slow down",
        );
        let secs = wait.as_secs_f64().ceil().max(1.0) as u64;
        r.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(secs));
        r
    }

    fn log_once(&self, who: (String, String), action: &str, detail: &str) {
        let key = (who.0.clone(), who.1.clone(), action.to_string());
        let first = {
            let mut g = self.opened.lock().expect("opened");
            if g.len() > 10_000 {
                let ttl = self.cfg.open_log_interval;
                g.retain(|_, t| t.elapsed() < ttl);
            }
            let now = Instant::now();
            match g.get(&key) {
                Some(t) if t.elapsed() < self.cfg.open_log_interval => false,
                _ => {
                    g.insert(key.clone(), now);
                    true
                }
            }
        };
        if first {
            self.audit.record(&who.1, action, &who.0, detail);
        }
    }

    /// Handles one request.
    pub async fn handle(&self, mut req: Request<Incoming>) -> Response<GwBody> {
        let pq = req
            .uri()
            .path_and_query()
            .map(|p| p.as_str().to_string())
            .unwrap_or_else(|| "/".into());
        let caller = match parse_caller(req.headers()) {
            Ok(c) => c,
            Err(()) => return text(StatusCode::BAD_REQUEST, "bad caller"),
        };
        // The credential header is for the gateway only; the app never sees it.
        req.headers_mut().remove(CALLER_HEADER);
        let Some(route) = parse_route(&pq) else {
            return self.unknown();
        };
        let (share, rest, public) = match route {
            Route::Private { id, rest } => (self.store.by_key(id), rest.to_string(), false),
            Route::Public { token, rest } => (self.store.by_token(token), rest.to_string(), true),
        };
        // A share waiting for its owner serves nothing yet, and a TCP share
        // on its Space's own cloud host never comes through here.
        let Some(share) = share
            .filter(|s| s.waiting.is_none() && !s.tcp.as_ref().is_some_and(|t| t.route == "host"))
        else {
            return self.unknown();
        };
        debug_assert_eq!(share.is_public(), public);
        if share.expired(now_ms()) {
            return text(StatusCode::GONE, "this link has ended");
        }
        let principal = match (&caller, public) {
            (Some(c), _) => c.principal(),
            (None, true) => format!("anonymous:{}", short(&share.key)),
            (None, false) => "anonymous".to_string(),
        };
        match decide(&share, caller.as_ref()) {
            Verdict::Allow => {}
            v => {
                self.log_once(
                    (share.handle.clone(), principal),
                    "denied",
                    if v == Verdict::Unauthenticated {
                        "not signed in"
                    } else {
                        "not allowed"
                    },
                );
                return if v == Verdict::Unauthenticated {
                    text(StatusCode::UNAUTHORIZED, "sign in to open this link")
                } else {
                    text(
                        StatusCode::FORBIDDEN,
                        "this link is not shared with your account",
                    )
                };
            }
        }
        let limited = |what| {
            let who = format!("anonymous:{}", short(&share.key));
            self.log_once((share.handle.clone(), who), "rate-limited", what);
        };
        if public && let Err(wait) = self.public_limit.check(&share.handle) {
            limited("public link over its request rate");
            return Self::throttled(wait);
        }
        // From here on the connection ends with the share.
        let conn = req.extensions_mut().remove::<Conn>().unwrap_or_default();
        let max = self.cfg.public_open;
        let Some(lease) = self.leases.take(&self.store, &share, &conn, max) else {
            limited("public link over its open connections");
            return Self::throttled(Duration::from_secs(1));
        };
        self.log_once(
            (share.handle.clone(), principal),
            "open",
            &share.target.describe(),
        );
        let resp = tokio::select! {
            r = self.serve(&share, req, &rest) => r,
            () = conn.cut() => return text(StatusCode::GONE, "this link has ended"),
        };
        if resp.status() == StatusCode::SWITCHING_PROTOCOLS {
            conn.keep(lease);
            return resp;
        }
        resp.map(|body| {
            Leased {
                body,
                _lease: lease,
            }
            .boxed()
        })
    }

    fn unknown(&self) -> Response<GwBody> {
        match self.unknown_limit.check("unknown") {
            Ok(()) => text(StatusCode::NOT_FOUND, "not found"),
            Err(wait) => Self::throttled(wait),
        }
    }

    async fn serve(&self, share: &Share, req: Request<Incoming>, rest: &str) -> Response<GwBody> {
        match &share.target {
            // A TCP share reaches a Space port only, never this computer.
            Target::Port { .. } | Target::File { .. } | Target::Dir { .. }
                if share.tcp.is_some() =>
            {
                text(
                    StatusCode::FORBIDDEN,
                    "a TCP share only reaches a port of its Space",
                )
            }
            Target::File { path } => {
                crate::files::serve(&Root::File(path.clone()), req.method(), rest, req.headers())
                    .await
            }
            Target::Dir { path } => {
                crate::files::serve(&Root::Dir(path.clone()), req.method(), rest, req.headers())
                    .await
            }
            Target::Port { port } => {
                self.forward(share, req, rest, format!("http://127.0.0.1:{port}"))
                    .await
            }
            Target::SpacePort { space, port } => {
                match self.resolver.resolve_space(space, *port).await {
                    Ok(base) if share.tcp.is_some() => self.tcp(share, req, base).await,
                    Ok(base) => self.forward(share, req, rest, base).await,
                    Err(e) => text(
                        StatusCode::BAD_GATEWAY,
                        &format!("the Space is not reachable: {e}"),
                    ),
                }
            }
        }
    }

    async fn forward(
        &self,
        _share: &Share,
        req: Request<Incoming>,
        rest: &str,
        base: String,
    ) -> Response<GwBody> {
        let authority = base
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .to_string();
        let host = req
            .headers()
            .get("x-forwarded-host")
            .or_else(|| req.headers().get(header::HOST))
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let proto = req
            .headers()
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .filter(|p| *p == "http" || *p == "https")
            .unwrap_or("https")
            .to_string();
        let mut headers = vec![
            // Dev servers check Host; the app sees the address it listens on.
            ("host".to_string(), authority.clone()),
            ("x-forwarded-proto".to_string(), proto.clone()),
        ];
        if !host.is_empty() {
            headers.push(("x-forwarded-host".to_string(), host.clone()));
        }
        let route = ProxyRoute {
            url: cua_sandbox_core::proxy::join_url(&base, rest),
            headers,
        };
        let resp = self.forwarder.forward(req, route).await;
        let (mut parts, body) = resp.into_parts();
        // An absolute redirect to the app's own address goes back to the link.
        if let Some(loc) = parts
            .headers
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            && let Some(rest_of) = loc.strip_prefix(&format!("http://{authority}"))
            // Port 30001 is not port 3000 with a `1` after it.
            && (rest_of.is_empty() || rest_of.starts_with(['/', '?', '#']))
            && !host.is_empty()
            && let Ok(v) = HeaderValue::from_str(&format!("{proto}://{host}{rest_of}"))
        {
            parts.headers.insert(header::LOCATION, v);
        }
        parts
            .headers
            .entry("x-robots-tag")
            .or_insert(HeaderValue::from_static("noindex"));
        parts
            .headers
            .entry(header::REFERRER_POLICY)
            .or_insert(HeaderValue::from_static("no-referrer"));
        Response::from_parts(
            parts,
            body.map_err(|e| Box::new(e) as crate::BoxError).boxed(),
        )
    }

    /// A public TCP share: the relay carries each client connection as a
    /// WebSocket (binary messages); this splices it to the Space port, the
    /// only place a TCP share reaches. Anything but a WebSocket is refused.
    async fn tcp(&self, share: &Share, req: Request<Incoming>, base: String) -> Response<GwBody> {
        let is_ws = req
            .headers()
            .get(header::UPGRADE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
        let address = share
            .tcp
            .as_ref()
            .map(|t| t.srv_name.clone().unwrap_or_else(|| t.address.clone()))
            .unwrap_or_default();
        if !is_ws {
            return text(
                StatusCode::BAD_REQUEST,
                &format!("this is a TCP share: connect a game or TCP client to {address}"),
            );
        }
        let Some(key) = req
            .headers()
            .get("sec-websocket-key")
            .map(|k| k.as_bytes().to_vec())
        else {
            return text(StatusCode::BAD_REQUEST, "missing sec-websocket-key");
        };
        let accept = tokio_tungstenite::tungstenite::handshake::derive_accept_key(&key);
        let target = base
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .to_string();
        // The resolver's base is the daemon's loopback forward into the
        // Space's port. Anything else (a LAN or metadata address, another
        // host) is refused, whatever produced it.
        if !is_loopback_authority(&target) {
            return text(
                StatusCode::FORBIDDEN,
                "a TCP share only reaches a port of its Space",
            );
        }
        // Connect before answering, so an unreachable port is a 502, not a
        // WebSocket that closes at once.
        let upstream = match tokio::net::TcpStream::connect(&target).await {
            Ok(s) => s,
            Err(e) => {
                return text(
                    StatusCode::BAD_GATEWAY,
                    &format!("nothing answers on the shared port: {e}"),
                );
            }
        };
        let _ = upstream.set_nodelay(true);
        let on_upgrade = hyper::upgrade::on(req);
        tokio::spawn(async move {
            let Ok(upgraded) = on_upgrade.await else {
                return;
            };
            let ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
                hyper_util::rt::TokioIo::new(upgraded),
                tokio_tungstenite::tungstenite::protocol::Role::Server,
                Some(
                    tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
                        .max_message_size(Some(MAX_TCP_MESSAGE))
                        .max_frame_size(Some(MAX_TCP_MESSAGE)),
                ),
            )
            .await;
            splice_tcp(ws, upstream).await;
        });
        let mut r = text(StatusCode::SWITCHING_PROTOCOLS, "");
        let h = r.headers_mut();
        h.remove(header::CONTENT_TYPE);
        h.remove(header::CONTENT_LENGTH);
        h.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        h.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        if let Ok(v) = HeaderValue::from_str(&accept) {
            h.insert("sec-websocket-accept", v);
        }
        r
    }

    /// Serves on a Unix socket at `path` (mode 0600, directory 0700) until
    /// the handle is dropped. A live socket there means another daemon is
    /// serving: an error, never a takeover.
    #[cfg(unix)]
    pub async fn serve_unix(self: Arc<Self>, path: &Path) -> crate::Result<GatewayHandle> {
        use std::os::unix::fs::PermissionsExt as _;
        if let Some(dir) = path.parent() {
            cua_home::create_private_dirs(dir)?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
        if std::fs::symlink_metadata(path).is_ok() {
            match tokio::net::UnixStream::connect(path).await {
                Ok(_) => {
                    return Err(crate::Error::Store(format!(
                        "{} is already served by another process",
                        path.display()
                    )));
                }
                Err(e) if cua_home::is_stale_socket(path, &e) => std::fs::remove_file(path)?,
                Err(e) => {
                    return Err(crate::Error::Store(format!(
                        "{} may be served by another process: {e}",
                        path.display()
                    )));
                }
            }
        }
        let listener = tokio::net::UnixListener::bind(path)?;
        let socket_id = socket_file_id(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        let gw = self;
        let task = tokio::spawn(async move {
            loop {
                let stream = accept(&listener, "share gateway").await;
                let gw = gw.clone();
                tokio::spawn(async move {
                    let conn = Conn::default();
                    let io = hyper_util::rt::TokioIo::new(conn.wrap(stream));
                    let of = conn.clone();
                    let svc = hyper::service::service_fn(move |mut req: Request<Incoming>| {
                        let gw = gw.clone();
                        req.extensions_mut().insert(of.clone());
                        async move { Ok::<_, std::convert::Infallible>(gw.handle(req).await) }
                    });
                    let serving = hyper::server::conn::http1::Builder::new()
                        .serve_connection(io, svc)
                        .with_upgrades();
                    // An upgraded connection has left `serving` by the time
                    // it is cut; its stream fails instead.
                    tokio::select! {
                        _ = serving => {}
                        () = conn.cut() => {}
                    }
                });
            }
        });
        Ok(GatewayHandle {
            path: path.to_path_buf(),
            socket_id,
            task: Some(task),
        })
    }
}

/// Whether `authority` (`host:port`) is this computer's loopback, where the
/// daemon's forwards into Spaces listen.
fn is_loopback_authority(authority: &str) -> bool {
    let host = match authority.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => h,
        _ => return false,
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// How long one side of a TCP share's connection may stay open once the other
/// has closed: time to take in the last bytes. An app that ignores the end of
/// its input would otherwise keep the connection, and its descriptors here,
/// for good.
const LEFT_BEHIND: Duration = Duration::from_secs(30);

/// Copies between the relay's WebSocket and the Space port until either
/// side closes.
/// The largest WebSocket message of a TCP share, as on the relay's side
/// (which sends what it read from a client in chunks of 32 KiB). A message is
/// held whole before it goes to the Space, once per open connection.
const MAX_TCP_MESSAGE: usize = 256 * 1024;

async fn splice_tcp<S>(ws: tokio_tungstenite::WebSocketStream<S>, upstream: tokio::net::TcpStream)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio_tungstenite::tungstenite::Message;

    let (mut up_read, mut up_write) = upstream.into_split();
    let (mut ws_write, mut ws_read) = ws.split();
    let to_space = async move {
        while let Some(Ok(msg)) = ws_read.next().await {
            let data = match msg {
                Message::Binary(d) => d,
                Message::Close(_) => break,
                _ => continue,
            };
            if up_write.write_all(&data).await.is_err() {
                break;
            }
        }
        let _ = up_write.shutdown().await;
    };
    let to_client = async move {
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            let n = match up_read.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            if ws_write
                .send(Message::Binary(buf[..n].to_vec().into()))
                .await
                .is_err()
            {
                break;
            }
        }
        let _ = ws_write.close().await;
    };
    tokio::pin!(to_space, to_client);
    let _ = tokio::select! {
        () = &mut to_space => tokio::time::timeout(LEFT_BEHIND, to_client).await,
        () = &mut to_client => tokio::time::timeout(LEFT_BEHIND, to_space).await,
    };
}

#[cfg(unix)]
fn socket_file_id(path: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::symlink_metadata(path)?;
    Ok((meta.dev(), meta.ino()))
}

/// A running gateway listener; dropping it stops it and removes the socket if
/// it still refers to the socket bound by this handle.
pub struct GatewayHandle {
    path: PathBuf,
    #[cfg(unix)]
    socket_id: (u64, u64),
    task: Option<tokio::task::JoinHandle<()>>,
}

impl GatewayHandle {
    /// The socket.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Stops the listener, waits for its accept task to finish, and removes the
    /// socket if it still matches the inode bound by this handle.
    pub async fn stop(mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
            let _ = t.await;
        }
    }
}

impl Drop for GatewayHandle {
    fn drop(&mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
        }
        #[cfg(unix)]
        let owned = socket_file_id(&self.path).ok() == Some(self.socket_id);
        #[cfg(not(unix))]
        let owned = true;
        if owned {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(all(test, unix))]
mod tcp_tests;
#[cfg(all(test, unix))]
mod tests;
