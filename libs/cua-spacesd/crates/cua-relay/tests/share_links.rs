// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua share` links through a real relay and a machine joined to it:
//! share origins, public links (anonymous, rate limited, revocable), the
//! browser sign-in (a mock OIDC provider with PKCE) and what each origin may
//! and may not do.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use cua_relay::oidc::testing::FakeIssuer;
use cua_relay::oidc::{OidcConfig, OidcValidator};
use cua_relay::server::{Relay, RelayConfig};
use cua_relay::share_web::{ShareLimits, ShareWebConfig};
use reqwest::{header, StatusCode};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const DOMAIN: &str = "relay.test";
const SID: &str = "0123456789abcdef";
const TOKEN: &str = "0123456789abcdef0123456789abcdef01234567";
/// A TCP share whose computer answers with one message of 1 MiB.
const FLOOD_TOKEN: &str = "f100df100df100df100df100df100df100df100d";
/// A TCP share whose computer stops reading.
const DEAF_TOKEN: &str = "dddddddddddddddddddddddddddddddddddddddd";

/// Reads the non-zero port assigned by `POST /v1/machines/{id}/tcp-shares`.
fn allocated_port(v: &Value) -> u16 {
    let port = u16::try_from(v["port"].as_u64().expect("port integer")).expect("port u16");
    assert_ne!(port, 0, "expected a bound port: {v}");
    port
}

/// A mock identity provider: discovery, a token endpoint that checks PKCE,
/// and `grant` to stand in for the user signing in at its login page.
struct Idp {
    base: String,
    issuer: FakeIssuer,
    codes: Mutex<HashMap<String, (String, String)>>,
}

impl Idp {
    fn grant(&self, user: &str, challenge: &str) -> String {
        let code = format!("code-{}", uuid::Uuid::new_v4().simple());
        self.codes
            .lock()
            .unwrap()
            .insert(code.clone(), (challenge.to_owned(), user.to_owned()));
        code
    }
}

async fn idp() -> Arc<Idp> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/realms/cua", listener.local_addr().unwrap());
    let idp = Arc::new(Idp {
        base: base.clone(),
        issuer: FakeIssuer::new(&base),
        codes: Mutex::default(),
    });
    let doc = json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/auth"),
        "token_endpoint": format!("{base}/token"),
    });
    async fn token(
        State(idp): State<Arc<Idp>>,
        Form(form): Form<HashMap<String, String>>,
    ) -> axum::response::Response {
        use base64::Engine as _;
        let Some((challenge, user)) = form
            .get("code")
            .and_then(|c| idp.codes.lock().unwrap().remove(c))
        else {
            return (StatusCode::BAD_REQUEST, "bad code").into_response();
        };
        let verifier = form.get("code_verifier").cloned().unwrap_or_default();
        let digest = ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes());
        let computed = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest.as_ref());
        if computed != challenge || form.get("client_id").map(String::as_str) != Some("share-web") {
            return (StatusCode::BAD_REQUEST, "pkce").into_response();
        }
        let access = idp.issuer.token(
            &user,
            Some(&format!("{user}@example.com")),
            "cua-relay",
            600,
        );
        axum::Json(json!({"access_token": access, "token_type": "Bearer"})).into_response()
    }
    let app = axum::Router::new()
        .route(
            "/realms/cua/.well-known/openid-configuration",
            get(move || {
                let doc = doc.clone();
                async move { axum::Json(doc) }
            }),
        )
        .route("/realms/cua/token", post(token))
        .with_state(idp.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    idp
}

/// The machine's app: reports what it was asked, and serves a page that
/// tries to set cookies beyond its origin.
async fn app() -> std::net::SocketAddr {
    async fn echo(uri: axum::http::Uri, headers: HeaderMap) -> axum::Json<Value> {
        let h: HashMap<String, String> = headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_owned()))
            .collect();
        axum::Json(json!({"uri": uri.to_string(), "headers": h}))
    }
    async fn html() -> impl IntoResponse {
        let mut r = axum::response::Response::new(axum::body::Body::from("<h1>hi</h1>"));
        let h = r.headers_mut();
        h.insert(
            header::CONTENT_TYPE,
            "text/html; charset=utf-8".parse().unwrap(),
        );
        h.append(
            header::SET_COOKIE,
            "a=1; Domain=relay.test; Path=/".parse().unwrap(),
        );
        h.append(
            header::SET_COOKIE,
            "cua_share_session=evil; Path=/".parse().unwrap(),
        );
        r
    }
    // A public TCP share's machine side (the daemon's gateway): a WebSocket
    // that echoes binary messages, as the Space port would answer.
    async fn tcp_echo(
        axum::extract::Path(token): axum::extract::Path<String>,
        ws: axum::extract::ws::WebSocketUpgrade,
    ) -> impl IntoResponse {
        ws.on_upgrade(move |mut socket| async move {
            while let Some(Ok(msg)) = socket.recv().await {
                if let axum::extract::ws::Message::Binary(mut b) = msg {
                    if token == DEAF_TOKEN {
                        return std::future::pending().await;
                    }
                    if token == FLOOD_TOKEN {
                        b = vec![1; 1 << 20].into();
                    }
                    if socket
                        .send(axum::extract::ws::Message::Binary(b))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        })
    }
    let app = axum::Router::new()
        .route("/share/pub/{token}/", get(tcp_echo))
        .route("/share/{sid}/html", get(html))
        .route("/share/pub/{token}/html", get(html))
        .fallback(echo);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    addr
}

struct Opts {
    host_mode: bool,
    web: bool,
    limits: ShareLimits,
    trusted_proxies: &'static str,
    keep_path_mode: bool,
    /// The relay's public URL (default: where it listens).
    public_url: Option<&'static str>,
    /// Port pool for public TCP shares (`Some((0, 0))` uses OS-assigned ports).
    tcp_ports: Option<(u16, u16)>,
    /// Per-share connection cap and byte rate of TCP shares (defaults when unset).
    tcp_caps: Option<(u32, u64)>,
    /// The token claim that names the account (default: `sub`).
    account_claim: Option<&'static str>,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            host_mode: true,
            web: true,
            limits: ShareLimits::default(),
            trusted_proxies: "",
            keep_path_mode: false,
            public_url: None,
            tcp_ports: None,
            tcp_caps: None,
            account_claim: None,
        }
    }
}

struct Env {
    relay: Relay,
    /// Where the relay listens, and its public URL.
    base: String,
    public: String,
    idp: Arc<Idp>,
    http: reqwest::Client,
    machine: String,
    stop: CancellationToken,
    _state: tempfile::TempDir,
}

impl Drop for Env {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Env {
    async fn start(o: Opts) -> Self {
        let idp = idp().await;
        let state = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let public = o.public_url.map_or_else(|| base.clone(), str::to_owned);
        let mut oidc = OidcConfig::new(idp.base.clone());
        if let Some(claim) = o.account_claim {
            oidc.account_claim = claim.into();
        }
        let relay = Relay::new(RelayConfig {
            oidc: Some(Arc::new(OidcValidator::with_jwks(oidc, idp.issuer.jwks()))),
            device_enrollment: false,
            state_file: Some(state.path().join("machines.json")),
            host_domain: o.host_mode.then(|| DOMAIN.to_owned()),
            keep_path_mode: o.keep_path_mode,
            tcp_shares: o
                .tcp_ports
                .map(|ports| cua_relay::tcp_shares::TcpShareConfig {
                    ports,
                    listen: std::net::IpAddr::from([127, 0, 0, 1]),
                    public_host: "tcp.relay.test".into(),
                    srv_domain: Some(DOMAIN.into()),
                    max_conns_per_share: o.tcp_caps.map(|c| c.0).unwrap_or(64),
                    bytes_per_sec: o.tcp_caps.map(|c| c.1).unwrap_or(4 << 20),
                    ..cua_relay::tcp_shares::TcpShareConfig::default()
                }),
            public_url: Some(public.clone()),
            share_web: o.web.then(|| ShareWebConfig {
                client_id: "share-web".into(),
                client_secret: None,
            }),
            share_limits: o.limits,
            trusted_proxies: cua_relay::proxies::TrustedProxies::parse(o.trusted_proxies).unwrap(),
            ..RelayConfig::default()
        });
        let serving = relay.clone();
        tokio::spawn(async move {
            let _ = serving.serve(listener, std::future::pending()).await;
        });
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let stop = CancellationToken::new();
        let local = app().await;
        let machine = uuid::Uuid::new_v4().simple().to_string();
        let reg: Value = http
            .post(format!("{base}/v1/machines"))
            .bearer_auth(
                idp.issuer
                    .token("ada", Some("ada@example.com"), "cua-relay", 600),
            )
            .json(&json!({"id": machine, "name": "ada laptop"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let mut join = cua_relay::client::JoinConfig::new(
            base.replace("http://", "ws://"),
            reg["machine_token"].as_str().unwrap().to_owned(),
            machine.clone(),
            local,
        );
        join.heartbeat = Duration::from_secs(2);
        tokio::spawn(cua_relay::client::run(join, stop.clone()));
        for _ in 0..200 {
            if relay.machine_ids().contains(&machine) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(relay.machine_ids().contains(&machine), "machine joined");
        Self {
            relay,
            base,
            public,
            idp,
            http,
            machine,
            stop,
            _state: state,
        }
    }

    fn token(&self, user: &str) -> String {
        self.idp
            .issuer
            .token(user, Some(&format!("{user}@example.com")), "cua-relay", 600)
    }

    fn private_host(&self, sid: &str) -> String {
        format!("s{sid}-{}.{DOMAIN}", &self.machine[..16])
    }

    fn public_host(&self, token: &str) -> String {
        format!("p{token}-{}.{DOMAIN}", &self.machine[..16])
    }

    fn get(&self, host: &str, path: &str) -> reqwest::RequestBuilder {
        self.http
            .get(format!("{}{path}", self.base))
            .header(header::HOST, host)
    }

    /// Signs a browser in on the private share origin `host`; returns the
    /// `cua_share_session=…` cookie pair.
    async fn sign_in(&self, host: &str, user: &str) -> String {
        let handoff = self.login_code(host, user, "/start?x=1").await;
        let r = self.redeem(host, &handoff).await;
        assert_eq!(r.status(), StatusCode::FOUND, "{:?}", r.text().await);
        let set = set_cookies(&r);
        assert_eq!(set.len(), 2, "{set:?}");
        for flag in ["HttpOnly", "SameSite=Lax", "Path=/", "Max-Age=43200"] {
            assert!(set[0].contains(flag), "{flag} in {}", set[0]);
        }
        assert!(!set[0].contains("Domain"), "host-only cookie: {}", set[0]);
        // The start cookie has done its job.
        let start = handoff.cookie.split('=').next().unwrap();
        assert!(set[1].starts_with(&format!("{start}=;")), "{}", set[1]);
        assert!(set[1].ends_with("Max-Age=0"), "{}", set[1]);
        pair(&set[0])
    }

    /// `GET /_cua/session` on `host` with the code and the start cookie.
    async fn redeem(&self, host: &str, handoff: &Handoff) -> reqwest::Response {
        self.get(host, &format!("/_cua/session?{}", handoff.query))
            .header(header::COOKIE, &handoff.cookie)
            .send()
            .await
            .unwrap()
    }

    /// Opens the share page without a credential: the sign-in URL it
    /// redirects to and the start cookie it sets.
    async fn open(&self, host: &str, path: &str) -> (url::Url, String) {
        let r = self
            .get(host, path)
            .header(header::ACCEPT, "text/html")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FOUND);
        let login = location(&r);
        assert!(
            login
                .as_str()
                .starts_with(&format!("{}/v1/web/login?", self.public)),
            "{login}"
        );
        let set = set_cookies(&r);
        assert_eq!(set.len(), 1, "{set:?}");
        assert!(set[0].contains("cua_share_start_"), "{}", set[0]);
        for flag in ["HttpOnly", "SameSite=Lax", "Path=/", "Max-Age=600"] {
            assert!(set[0].contains(flag), "{flag} in {}", set[0]);
        }
        (login, pair(&set[0]))
    }

    /// `url` of the relay's public origin, asked where the relay listens.
    fn on_relay(&self, url: &url::Url) -> reqwest::RequestBuilder {
        self.http.get(format!(
            "{}{}?{}",
            self.base,
            url.path(),
            url.query().unwrap_or("")
        ))
    }

    /// Starts the sign-in at `login`: what the identity provider is asked,
    /// and the login cookie.
    async fn start_login(&self, login: &url::Url) -> (HashMap<String, String>, String) {
        let r = self.on_relay(login).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::FOUND);
        let auth = location(&r);
        assert!(auth
            .as_str()
            .starts_with(&format!("{}/auth", self.idp.base)));
        let q: HashMap<_, _> = auth.query_pairs().into_owned().collect();
        assert_eq!(q["response_type"], "code");
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!(q["client_id"], "share-web");
        assert_eq!(
            q["redirect_uri"],
            format!("{}/v1/web/callback", self.public)
        );
        let set = set_cookies(&r);
        assert_eq!(set.len(), 1, "{set:?}");
        assert!(set[0].contains("cua_share_login_"), "{}", set[0]);
        for flag in ["HttpOnly", "SameSite=Lax", "Path=/", "Max-Age=600"] {
            assert!(set[0].contains(flag), "{flag} in {}", set[0]);
        }
        (q, pair(&set[0]))
    }

    /// The identity provider sends the browser with `cookie` back.
    async fn callback(&self, code: &str, state: &str, cookie: &str) -> reqwest::Response {
        self.http
            .get(format!("{}/v1/web/callback", self.base))
            .query(&[("code", code), ("state", state)])
            .header(header::COOKIE, cookie)
            .send()
            .await
            .unwrap()
    }

    /// Walks the browser sign-in up to the one-time code.
    async fn login_code(&self, host: &str, user: &str, path: &str) -> Handoff {
        let (login, start) = self.open(host, path).await;
        let (q, cookie) = self.start_login(&login).await;
        let code = self.idp.grant(user, &q["code_challenge"]);
        let r = self.callback(&code, &q["state"], &cookie).await;
        assert_eq!(r.status(), StatusCode::FOUND, "{:?}", r.text().await);
        let cleared = set_cookies(&r);
        let name = cookie.split('=').next().unwrap();
        assert_eq!(cleared.len(), 1, "{cleared:?}");
        assert!(cleared[0].starts_with(&format!("{name}=;")), "{cleared:?}");
        assert!(cleared[0].ends_with("Max-Age=0"), "{cleared:?}");
        let back = location(&r);
        assert_eq!(back.scheme(), self.public.split(':').next().unwrap());
        assert_eq!(back.host_str(), Some(host));
        assert_eq!(back.port(), None);
        assert_eq!(back.path(), "/_cua/session");
        Handoff {
            query: back.query().unwrap().to_owned(),
            cookie: start,
        }
    }
}

/// The end of a browser's sign-in: the query of `/_cua/session`
/// (`code=...&to=...`) and the start cookie of that browser.
struct Handoff {
    query: String,
    cookie: String,
}

fn location(r: &reqwest::Response) -> url::Url {
    url::Url::parse(r.headers()[header::LOCATION].to_str().unwrap()).unwrap()
}

fn set_cookies(r: &reqwest::Response) -> Vec<String> {
    r.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().to_owned())
        .collect()
}

/// `name=value` of a `Set-Cookie`.
fn pair(set: &str) -> String {
    set.split(';').next().unwrap().to_owned()
}

fn claims_of(assertion: &str) -> Value {
    use base64::Engine as _;
    let body = assertion.split('.').nth(1).unwrap();
    serde_json::from_slice(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(body)
            .unwrap(),
    )
    .unwrap()
}

#[tokio::test]
async fn a_browser_signs_in_once_and_reaches_the_app_on_its_own_origin() {
    let env = Env::start(Opts::default()).await;
    let host = env.private_host(SID);
    let cookie = env.sign_in(&host, "ada").await;

    let r = env
        .get(&host, "/page?x=1")
        .header(header::COOKIE, format!("theme=dark; {cookie}"))
        .header("x-forwarded-host", "evil.example")
        .header("x-cua-share-caller", r#"{"account":"eve"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let seen: Value = r.json().await.unwrap();
    // The app sees its own root, rewritten for the machine, with the real
    // public host, the relay's verdict and none of the credentials.
    assert_eq!(seen["uri"], format!("/share/{SID}/page?x=1"));
    let h = &seen["headers"];
    assert_eq!(h["x-forwarded-host"], host.as_str());
    assert_eq!(h["x-forwarded-proto"], "http");
    assert_eq!(h["cookie"], "theme=dark", "{h}");
    assert!(h.get("x-cua-share-caller").is_none());
    assert!(h.get("authorization").is_none());
    let claims = claims_of(h["x-cua-relay-assertion"].as_str().unwrap());
    assert_eq!(claims["sub"], "ada");
    assert_eq!(claims["role"], "owner");
    assert_eq!(claims["aud"], env.machine.as_str());

    // The page may render here, but its cookies stay on this origin.
    let r = env
        .get(&host, "/html")
        .header(header::COOKIE, cookie.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(r.headers()[header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .starts_with("text/html"));
    assert_eq!(r.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(r.headers()[header::REFERRER_POLICY], "no-referrer");
    assert_eq!(r.headers()[header::X_FRAME_OPTIONS], "SAMEORIGIN");
    assert_eq!(r.headers()["x-robots-tag"], "noindex, nofollow");
    assert_eq!(
        r.headers()[header::CONTENT_SECURITY_POLICY],
        "frame-ancestors 'self'"
    );
    let cookies: Vec<_> = r
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().to_owned())
        .collect();
    assert_eq!(cookies, ["a=1; Path=/"]);
}

#[tokio::test]
async fn isolated_share_over_h2c_keeps_sameorigin_frame_options() {
    let env = Env::start(Opts::default()).await;
    let host = env.private_host(SID);
    let cookie = env.sign_in(&host, "ada").await;

    let addr = env.base.strip_prefix("http://").unwrap();
    let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http2::handshake(
        hyper_util::rt::TokioExecutor::new(),
        hyper_util::rt::TokioIo::new(tcp),
    )
    .await
    .unwrap();
    let conn_task = tokio::spawn(async move {
        let _ = conn.await;
    });

    let req = axum::http::Request::builder()
        .method(axum::http::Method::GET)
        .uri(format!("http://{host}/html"))
        .version(axum::http::Version::HTTP_2)
        .header(header::HOST, &host)
        .header(header::COOKIE, &cookie)
        .body(http_body_util::Empty::<bytes::Bytes>::new())
        .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    assert_eq!(resp.version(), axum::http::Version::HTTP_2);
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(resp.headers()[header::REFERRER_POLICY], "no-referrer");
    assert_eq!(resp.headers()[header::X_FRAME_OPTIONS], "SAMEORIGIN");
    assert_eq!(
        resp.headers()[header::CONTENT_SECURITY_POLICY],
        "frame-ancestors 'self'"
    );

    // Relay-generated responses on isolated share origins still get DENY over h2c.
    let other = env.private_host("fedcba9876543210");
    let req = axum::http::Request::builder()
        .method(axum::http::Method::GET)
        .uri(format!("http://{other}/html"))
        .version(axum::http::Version::HTTP_2)
        .header(header::HOST, &other)
        .header(header::COOKIE, &cookie)
        .header(header::ACCEPT, "text/html")
        .body(http_body_util::Empty::<bytes::Bytes>::new())
        .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    assert_eq!(resp.version(), axum::http::Version::HTTP_2);
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert_eq!(resp.headers()[header::X_FRAME_OPTIONS], "DENY");
    assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");

    drop(sender);
    conn_task.abort();
}

/// HTTP/2 clients name the host in `:authority` alone.
#[tokio::test]
async fn h2c_requests_are_routed_by_their_authority() {
    let env = Env::start(Opts::default()).await;
    let addr = env.base.strip_prefix("http://").unwrap();
    let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http2::handshake(
        hyper_util::rt::TokioExecutor::new(),
        hyper_util::rt::TokioIo::new(tcp),
    )
    .await
    .unwrap();
    let conn_task = tokio::spawn(async move {
        let _ = conn.await;
    });
    let get = |host: &str, path: &str| {
        axum::http::Request::builder()
            .uri(format!("http://{host}{path}"))
            .version(axum::http::Version::HTTP_2)
            .header(
                header::AUTHORIZATION,
                format!("Bearer {}", env.token("ada")),
            )
    };
    let empty = http_body_util::Empty::<bytes::Bytes>::new;

    // The computer's own host.
    let machine = format!("{}.{DOMAIN}", env.machine);
    let r = sender
        .send_request(get(&machine, "/hello").body(empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    // On a share's host every path is the app's, not the relay's own route.
    let share = env.private_host(SID);
    let r = sender
        .send_request(get(&share, "/healthz").body(empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    // A `Host` that says otherwise does not count.
    let r = sender
        .send_request(
            get(&share, "/healthz")
                .header(header::HOST, "relay.example")
                .body(empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    drop(sender);
    conn_task.abort();
}

#[tokio::test]
async fn the_cookie_is_good_for_one_share_origin_and_nothing_else() {
    let env = Env::start(Opts::default()).await;
    let host = env.private_host(SID);
    let cookie = env.sign_in(&host, "ada").await;

    // Another share of the same machine: signed in there? No.
    let other = env.private_host("fedcba9876543210");
    let r = env
        .get(&other, "/x")
        .header(header::COOKIE, cookie.clone())
        .header(header::ACCEPT, "text/html")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FOUND, "sent to sign in again");
    assert_eq!(r.headers()[header::X_FRAME_OPTIONS], "DENY");
    assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
    let r = env
        .get(&other, "/x")
        .header(header::COOKIE, cookie.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    // The machine's own origin, path mode style requests, a public origin
    // and any other route ignore it.
    let bare = format!("{}.{DOMAIN}", env.machine);
    for (host, path) in [
        (bare.as_str(), format!("/share/{SID}/x")),
        (bare.as_str(), "/cua.env.v1.SystemService/Health".to_owned()),
        (bare.as_str(), "/files?path=/etc/passwd".to_owned()),
    ] {
        let r = env
            .get(host, &path)
            .header(header::COOKIE, cookie.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{host}{path}");
    }
    let r = env
        .get(&env.public_host(TOKEN), "/x")
        .header(header::COOKIE, cookie.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let seen: Value = r.json().await.unwrap();
    assert!(seen["headers"].get("x-cua-relay-assertion").is_none());
    assert!(seen["headers"].get("cookie").is_none(), "{seen}");

    // A cookie signed by another relay key, or a made-up one, is refused.
    let forged = cua_relay::assertion::RelayKey::generate()
        .sign_json("cua-share-session", &json!({"sub": "ada"}));
    for bad in [
        format!("cua_share_session={forged}"),
        "cua_share_session=abc.def.ghi".into(),
    ] {
        let r = env
            .get(&host, "/x")
            .header(header::COOKIE, bad)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }
}

#[tokio::test]
async fn login_codes_are_one_time_and_bound_to_their_share_origin() {
    let env = Env::start(Opts::default()).await;
    let host = env.private_host(SID);
    let handoff = env.login_code(&host, "ada", "/").await;
    let ok = env.redeem(&host, &handoff).await;
    assert_eq!(ok.status(), StatusCode::FOUND);
    let again = env.redeem(&host, &handoff).await;
    assert_eq!(again.status(), StatusCode::FORBIDDEN, "one time only");

    // A code for one share does not open another, nor the machine's origin.
    let handoff = env.login_code(&host, "ada", "/").await;
    let other = env.private_host("fedcba9876543210");
    let r = env.redeem(&other, &handoff).await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let r = env
        .redeem(&format!("{}.{DOMAIN}", env.machine), &handoff)
        .await;
    assert!(!r.headers().contains_key(header::SET_COOKIE));
    // A relay session token is not a code, and vice versa.
    let wrong = env
        .relay
        .signing_key()
        .sign_json("cua-share-session", &json!({"x": 1}));
    let r = env
        .get(&host, &format!("/_cua/session?code={wrong}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    // `to` cannot leave the origin.
    let mut handoff = env.login_code(&host, "ada", "/").await;
    let code = handoff.query.split('&').next().unwrap().to_owned();
    handoff.query = format!("{code}&to=//evil.example/");
    let r = env.redeem(&host, &handoff).await;
    assert_eq!(r.headers()[header::LOCATION], "/");
}

#[tokio::test]
async fn the_sign_in_only_returns_to_share_origins_of_this_relay() {
    let env = Env::start(Opts::default()).await;
    for ret in [
        "https://evil.example/".to_owned(),
        format!("http://{}.{DOMAIN}/", env.machine),
        format!(
            "http://{}.{DOMAIN}/",
            env.public_host(TOKEN).split('.').next().unwrap()
        ),
        format!("http://evil@{}/", env.private_host(SID)),
        "javascript:alert(1)".to_owned(),
        format!("http://:pw@{}/", env.private_host(SID)),
        // A port or scheme that is not the relay's.
        format!("http://{}:25565/", env.private_host(SID)),
        format!("https://{}/", env.private_host(SID)),
        // Right shape, no such machine.
        format!("http://s{SID}-aaaaaaaaaaaa.{DOMAIN}/"),
    ] {
        let r = env
            .http
            .get(format!("{}/v1/web/login", env.base))
            .query(&[("return", ret.as_str())])
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{ret}");
    }
    // An unknown state, or a replayed one, finishes nothing.
    let r = env
        .http
        .get(format!("{}/v1/web/callback?code=x&state=nope", env.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
}

/// Public TCP shares hand out ports on the same names as share links, so a
/// share host on another port, or without TLS, can be somebody else.
#[tokio::test]
async fn on_https_a_sign_in_never_returns_to_another_port_or_to_plain_http() {
    let env = Env::start(Opts {
        public_url: Some("https://relay.test"),
        ..Opts::default()
    })
    .await;
    let host = env.private_host(SID);
    let bind = "0".repeat(64);
    let login = |ret: String| {
        env.http
            .get(format!("{}/v1/web/login", env.base))
            .query(&[("return", ret.as_str()), ("bind", bind.as_str())])
            .send()
    };
    for ret in [
        format!("https://{host}:25565/"),
        format!("https://{host}:80/"),
        format!("https://{host}:8443/"),
        format!("http://{host}/"),
        format!("http://{host}:443/"),
        format!("http://{host}:25565/"),
    ] {
        let r = login(ret.clone()).await.unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{ret}");
        assert!(set_cookies(&r).is_empty(), "{ret}");
    }
    for ret in [format!("https://{host}/a"), format!("https://{host}:443/a")] {
        let r = login(ret.clone()).await.unwrap();
        assert_eq!(r.status(), StatusCode::FOUND, "{ret}");
    }

    // The whole sign-in, with cookies that no sibling host can set.
    let (url, start) = env.open(&host, "/page").await;
    assert!(start.starts_with("__Host-cua_share_start_"), "{start}");
    let (_, cookie) = env.start_login(&url).await;
    assert!(cookie.starts_with("__Host-cua_share_login_"), "{cookie}");
    let handoff = env.login_code(&host, "ada", "/page").await;
    // The code is no good under a share host on another port.
    let r = env.redeem(&format!("{host}:25565"), &handoff).await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    assert!(set_cookies(&r).is_empty());
    let r = env.redeem(&host, &handoff).await;
    assert_eq!(r.status(), StatusCode::FOUND);
    let set = set_cookies(&r);
    assert!(set[0].starts_with("__Host-cua_share_session="), "{set:?}");
    assert!(set.iter().all(|c| c.contains("; Secure")), "{set:?}");
    let session = pair(&set[0]);
    for (host, cookie, status) in [
        (host.clone(), session.clone(), StatusCode::OK),
        (format!("{host}:443"), session.clone(), StatusCode::OK),
        (
            format!("{host}:25565"),
            session.clone(),
            StatusCode::UNAUTHORIZED,
        ),
        // Without the prefix a sibling share could have planted it.
        (
            host.clone(),
            session.trim_start_matches("__Host-").to_owned(),
            StatusCode::UNAUTHORIZED,
        ),
    ] {
        let r = env
            .get(&host, "/x")
            .header(header::COOKIE, &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), status, "{host} {cookie}");
    }
}

/// Nobody can sign another person's browser in as themselves, at either end
/// of the sign-in, nor use a code that leaked from it.
#[tokio::test]
async fn only_the_browser_that_started_a_sign_in_finishes_it() {
    let env = Env::start(Opts::default()).await;
    let host = env.private_host(SID);
    let (login, _) = env.open(&host, "/").await;
    let (eve, eve_cookie) = env.start_login(&login).await;
    let (login, _) = env.open(&host, "/").await;
    let (ada, ada_cookie) = env.start_login(&login).await;

    // Eve's finished sign-in, opened by a browser without her cookie, with
    // the cookie of its own sign-in, or with that under Eve's cookie name.
    let code = env.idp.grant("eve", &eve["code_challenge"]);
    let renamed = format!(
        "{}={}",
        eve_cookie.split_once('=').unwrap().0,
        ada_cookie.split_once('=').unwrap().1
    );
    for cookie in ["a=1", ada_cookie.as_str(), renamed.as_str()] {
        let r = env.callback(&code, &eve["state"], cookie).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{cookie}");
        assert!(!r.headers().contains_key(header::LOCATION));
    }
    // Eve's code under Ada's state: PKCE ties it to Eve's sign-in.
    let stolen = env.idp.grant("eve", &eve["code_challenge"]);
    let r = env.callback(&stolen, &ada["state"], &ada_cookie).await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    // Refusing them spent nothing: Eve's own browser still finishes.
    let r = env.callback(&code, &eve["state"], &eve_cookie).await;
    assert_eq!(r.status(), StatusCode::FOUND);

    // The one-time code works only next to the start cookie of its browser,
    // and a refused try does not use it up.
    let handoff = env.login_code(&host, "ada", "/").await;
    let (_, other_start) = env.open(&host, "/").await;
    let forged = format!("{}=guess", handoff.cookie.split_once('=').unwrap().0);
    for cookie in ["a=1".to_owned(), other_start, forged] {
        let r = env
            .redeem(
                &host,
                &Handoff {
                    query: handoff.query.clone(),
                    cookie: cookie.clone(),
                },
            )
            .await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "{cookie}");
        assert!(set_cookies(&r).is_empty());
    }
    let r = env.redeem(&host, &handoff).await;
    assert_eq!(r.status(), StatusCode::FOUND);
}

#[tokio::test]
async fn a_sign_in_starts_on_the_share_origin_and_keeps_its_page() {
    let env = Env::start(Opts::default()).await;
    let host = env.private_host(SID);
    // Without the start cookie's hash the browser goes to the share first.
    for bind in ["", "&bind=", "&bind=nothex"] {
        let r = env
            .http
            .get(format!(
                "{}/v1/web/login?return=http%3A%2F%2F{host}%2Fa%3Fb%3D1{bind}",
                env.base
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FOUND);
        assert_eq!(location(&r).as_str(), format!("http://{host}/a?b=1"));
        assert!(set_cookies(&r).is_empty());
    }
    // It returns to the page it was opened for, or to the share's root when
    // that would not fit in a cookie.
    for (path, to) in [
        ("/a?b=1&c=%2F".to_owned(), "/a?b=1&c=%2F"),
        (format!("/a?b={}", "x".repeat(4000)), "/"),
    ] {
        let handoff = env.login_code(&host, "ada", &path).await;
        let r = env.redeem(&host, &handoff).await;
        assert_eq!(r.headers()[header::LOCATION], to);
    }
}

/// Anyone can start a sign-in, so starting them must not use the relay up:
/// it keeps nothing, and one started before thousands of others finishes.
#[tokio::test]
async fn abandoned_sign_ins_do_not_block_anyone() {
    use futures_util::StreamExt as _;
    let env = Env::start(Opts::default()).await;
    let host = env.private_host(SID);
    let (login, start) = env.open(&host, "/").await;
    let (first, cookie) = env.start_login(&login).await;
    let refused = futures_util::stream::iter(0..4_200)
        .map(|_| env.on_relay(&login).send())
        .buffer_unordered(32)
        .filter(|r| std::future::ready(r.as_ref().unwrap().status() != StatusCode::FOUND))
        .count()
        .await;
    assert_eq!(refused, 0);
    let code = env.idp.grant("ada", &first["code_challenge"]);
    let r = env.callback(&code, &first["state"], &cookie).await;
    assert_eq!(r.status(), StatusCode::FOUND);
    let handoff = Handoff {
        query: location(&r).query().unwrap().to_owned(),
        cookie: start,
    };
    let r = env.redeem(&host, &handoff).await;
    assert_eq!(r.status(), StatusCode::FOUND);
    env.sign_in(&host, "ada").await;
}

#[tokio::test]
async fn one_browser_signs_in_from_several_tabs_and_holds_few_cookies() {
    let env = Env::start(Opts::default()).await;
    let host = env.private_host(SID);
    let (login, _) = env.open(&host, "/").await;
    let mut jar: Vec<String> = Vec::new();
    let mut states = Vec::new();
    for _ in 0..6 {
        let r = env
            .on_relay(&login)
            .header(header::COOKIE, format!("a=1; {}", jar.join("; ")))
            .send()
            .await
            .unwrap();
        let q: HashMap<_, _> = location(&r).query_pairs().into_owned().collect();
        states.push((q["state"].clone(), q["code_challenge"].clone()));
        for set in set_cookies(&r) {
            let name = set.split('=').next().unwrap().to_owned();
            jar.retain(|c| c.split('=').next() != Some(&name));
            if !set.ends_with("Max-Age=0") {
                jar.push(pair(&set));
            }
        }
        assert!(jar.len() <= 4, "{}", jar.len());
    }
    let jar = jar.join("; ");
    for (i, (state, challenge)) in states.iter().enumerate() {
        let code = env.idp.grant("ada", challenge);
        let status = env.callback(&code, state, &jar).await.status();
        // The oldest two gave way.
        let expected = if i < 2 {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::FOUND
        };
        assert_eq!(status, expected, "tab {i}");
    }
}

#[tokio::test]
async fn without_a_web_client_a_browser_without_a_token_is_just_refused() {
    let env = Env::start(Opts {
        web: false,
        ..Opts::default()
    })
    .await;
    let r = env
        .get(&env.private_host(SID), "/")
        .header(header::ACCEPT, "text/html")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let r = env
        .http
        .get(format!("{}/v1/web/login?return=x", env.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    // A bearer token still works on the share origin.
    let r = env
        .get(&env.private_host(SID), "/api")
        .bearer_auth(env.token("ada"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
}

#[tokio::test]
async fn a_stranger_cannot_use_somebody_elses_private_share() {
    let env = Env::start(Opts::default()).await;
    let host = env.private_host(SID);
    // Bob signs in fine, but the machine is not shared with him.
    let cookie = env.sign_in(&host, "bob").await;
    let r = env
        .get(&host, "/x")
        .header(header::COOKIE, cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let r = env
        .get(&host, "/x")
        .bearer_auth(env.token("bob"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn public_links_need_no_account_and_are_confined() {
    let env = Env::start(Opts::default()).await;
    let host = env.public_host(TOKEN);
    let r = env
        .get(&host, "/report/index.html?v=2")
        .header(header::AUTHORIZATION, "Bearer secret")
        .header("cookie", "cua_share_session=x; keep=1")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let seen: Value = r.json().await.unwrap();
    assert_eq!(
        seen["uri"],
        format!("/share/pub/{TOKEN}/report/index.html?v=2")
    );
    let h = &seen["headers"];
    assert!(h.get("authorization").is_none(), "{h}");
    assert!(h.get("x-cua-relay-assertion").is_none());
    assert_eq!(h["cookie"], "keep=1");
    assert_eq!(h["x-forwarded-host"], host.as_str());

    // The page renders on its own origin and cannot set a parent cookie.
    let r = env.get(&host, "/html").send().await.unwrap();
    assert!(r.headers()[header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .starts_with("text/html"));
    assert_eq!(r.headers()[header::SET_COOKIE], "a=1; Path=/");

    // The owner stopping sharing the machine ends public links too.
    let r = env
        .http
        .post(format!(
            "{}/v1/machines/{}/stop-sharing",
            env.base, env.machine
        ))
        .bearer_auth(env.token("ada"))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.status());
    let r = env.get(&host, "/x").send().await.unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn public_links_are_rate_limited_per_address_and_per_machine() {
    let env = Env::start(Opts {
        limits: ShareLimits {
            per_ip_rps: 0.2,
            per_ip_burst: 3.0,
            per_machine_rps: 0.2,
            per_machine_burst: 5.0,
        },
        // The test client is on loopback, like a proxy in front of the relay.
        trusted_proxies: "127.0.0.1/32",
        ..Opts::default()
    })
    .await;
    let host = env.public_host(TOKEN);
    let mut codes = Vec::new();
    for _ in 0..4 {
        let r = env
            .get(&host, "/x")
            .header("x-forwarded-for", "203.0.113.7")
            .send()
            .await
            .unwrap();
        codes.push((r.status(), r.headers().get(header::RETRY_AFTER).cloned()));
    }
    assert_eq!(
        codes[..3].iter().filter(|c| c.0 == StatusCode::OK).count(),
        3
    );
    assert_eq!(codes[3].0, StatusCode::TOO_MANY_REQUESTS);
    let wait: u64 = codes[3]
        .1
        .as_ref()
        .unwrap()
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=10).contains(&wait), "{wait}");
    // Another address has its own bucket...
    let r = env
        .get(&host, "/x")
        .header("x-forwarded-for", "198.51.100.9")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    // ...until the machine's own budget is spent.
    let mut refused = false;
    for i in 0..6 {
        let r = env
            .get(&host, "/x")
            .header("x-forwarded-for", format!("192.0.2.{i}"))
            .send()
            .await
            .unwrap();
        refused |= r.status() == StatusCode::TOO_MANY_REQUESTS;
    }
    assert!(refused, "the per-machine bucket ran dry");
    // The limit is for anonymous links: the owner's bearer on the private
    // origin is untouched.
    let r = env
        .get(&env.private_host(SID), "/x")
        .bearer_auth(env.token("ada"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
}

#[tokio::test]
async fn an_ipv6_client_cannot_pick_a_new_bucket_within_its_64() {
    let env = Env::start(Opts {
        limits: ShareLimits {
            per_ip_rps: 0.01,
            per_ip_burst: 2.0,
            per_machine_rps: 100.0,
            per_machine_burst: 100.0,
        },
        trusted_proxies: "127.0.0.1/32",
        ..Opts::default()
    })
    .await;
    let host = env.public_host(TOKEN);
    for (from, status) in [
        ("2001:db8:1:2::1", StatusCode::OK),
        ("2001:db8:1:2::2", StatusCode::OK),
        ("2001:db8:1:2:a:b:c:d", StatusCode::TOO_MANY_REQUESTS),
        ("2001:db8:1:3::1", StatusCode::OK),
        // IPv4 stays per address, however it is written.
        ("203.0.113.7", StatusCode::OK),
        ("::ffff:203.0.113.7", StatusCode::OK),
        ("203.0.113.7", StatusCode::TOO_MANY_REQUESTS),
        ("::ffff:203.0.113.8", StatusCode::OK),
    ] {
        let r = env
            .get(&host, "/x")
            .header("x-forwarded-for", from)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), status, "{from}");
    }
}

#[tokio::test]
async fn path_mode_serves_shares_but_never_renders_their_html() {
    let env = Env::start(Opts {
        host_mode: false,
        web: false,
        ..Opts::default()
    })
    .await;
    let m = &env.machine;
    // Private: a bearer is required, and the owner's gets through.
    let r = env
        .http
        .get(format!("{}/m/{m}/share/{SID}/x", env.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let r = env
        .http
        .get(format!("{}/m/{m}/share/{SID}/x", env.base))
        .bearer_auth(env.token("ada"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let seen: Value = r.json().await.unwrap();
    assert_eq!(seen["uri"], format!("/share/{SID}/x"));
    assert_eq!(seen["headers"]["x-forwarded-prefix"], format!("/m/{m}"));
    // Public: anonymous.
    let r = env
        .http
        .get(format!("{}/m/{m}/share/pub/{TOKEN}/x", env.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    // HTML stays blocked on the relay's shared origin (S6).
    let r = env
        .http
        .get(format!("{}/m/{m}/share/pub/{TOKEN}/html", env.base))
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.headers()[header::CONTENT_TYPE],
        "application/octet-stream"
    );
    assert_eq!(r.headers()[header::CONTENT_DISPOSITION], "attachment");
    assert!(!r.headers().contains_key(header::SET_COOKIE));
    // Anything that is not a share path still needs credentials.
    let r = env
        .http
        .get(format!("{}/m/{m}/files?path=/etc/passwd", env.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn kept_path_mode_sends_browsers_on_old_links_to_the_share_origin() {
    let env = Env::start(Opts {
        web: false,
        keep_path_mode: true,
        ..Opts::default()
    })
    .await;
    let m = &env.machine;
    // An old public link opened by a browser: the same path on its own origin.
    let r = env
        .http
        .get(format!("{}/m/{m}/share/pub/{TOKEN}/report/?v=2", env.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::PERMANENT_REDIRECT);
    let host = env.public_host(TOKEN);
    assert_eq!(
        r.headers()[header::LOCATION],
        format!("http://{host}/report/?v=2").as_str()
    );
    let r = env.get(&host, "/report/?v=2").send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let seen: Value = r.json().await.unwrap();
    assert_eq!(seen["uri"], format!("/share/pub/{TOKEN}/report/?v=2"));
    // An old private link: the same, to the private share origin.
    let r = env
        .http
        .get(format!("{}/m/{m}/share/{SID}/", env.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::PERMANENT_REDIRECT);
    let location = r.headers()[header::LOCATION].to_str().unwrap().to_owned();
    assert!(
        location.starts_with(&format!("http://s{SID}-{}", &m[..16])),
        "{location}"
    );
    // A tool with the account's token keeps path mode.
    let r = env
        .http
        .get(format!("{}/m/{m}/share/{SID}/x", env.base))
        .bearer_auth(env.token("ada"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let seen: Value = r.json().await.unwrap();
    assert_eq!(seen["uri"], format!("/share/{SID}/x"));
    // Path mode for everything else is still forwarded (and still gated).
    let r = env
        .http
        .get(format!("{}/m/{m}/files?path=/etc/passwd", env.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    // The directory lists the machine on its own origin.
    let r: Value = env
        .http
        .get(format!("{}/v1/machines/{m}", env.base))
        .bearer_auth(env.token("ada"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["url"], format!("http://{m}.{DOMAIN}"), "{r}");
}

#[tokio::test]
async fn share_origins_belong_to_the_app_and_resolve_one_machine() {
    let env = Env::start(Opts::default()).await;
    // The relay's own routes do not shadow the app on a share origin.
    let r = env
        .get(&env.private_host(SID), "/healthz")
        .bearer_auth(env.token("ada"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let seen: Value = r.json().await.unwrap();
    assert_eq!(seen["uri"], format!("/share/{SID}/healthz"));
    // Only the machine's exact label resolves: not another one, a shorter
    // prefix of the id, or the whole id.
    for label in ["ffffffffffffffff", &env.machine[..12], &env.machine] {
        let r = env
            .get(&format!("s{SID}-{label}.{DOMAIN}"), "/")
            .bearer_auth(env.token("ada"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{label}");
    }
    // The machine's own origin keeps HTML blocked and cookies stripped.
    let r = env
        .get(
            &format!("{}.{DOMAIN}", env.machine),
            &format!("/share/pub/{TOKEN}/html"),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.headers()[header::CONTENT_TYPE],
        "application/octet-stream"
    );
    assert!(!r.headers().contains_key(header::SET_COOKIE));
}

#[tokio::test]
async fn a_similar_machine_id_leaves_existing_share_links_alone() {
    let env = Env::start(Opts::default()).await;
    let register = |user: &str, id: &str| {
        env.http
            .post(format!("{}/v1/machines", env.base))
            .bearer_auth(env.token(user))
            .json(&json!({"id": id, "name": "other"}))
            .send()
    };
    let label = &env.machine[..16];
    // Neither another account nor the same one can register an id that
    // would get the same share label.
    for (user, id) in [
        ("bob", format!("{label}extra")),
        ("bob", label.to_owned()),
        ("ada", format!("{}0000", &env.machine[..28])),
    ] {
        let r = register(user, &id).await.unwrap();
        assert_eq!(r.status(), StatusCode::CONFLICT, "{user} {id}");
    }
    // An id of another form gets a label of its own, returned to the client.
    let r = register("bob", &format!("space-{label}")).await.unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    let reg: Value = r.json().await.unwrap();
    let issued = reg["machine"]["share_label"].as_str().unwrap().to_owned();
    assert_eq!(issued.len(), 16);
    assert_ne!(issued, label);
    // The machine's private and public links serve as before.
    let r = env
        .get(&env.private_host(SID), "/x")
        .bearer_auth(env.token("ada"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let seen: Value = r.json().await.unwrap();
    assert_eq!(seen["uri"], format!("/share/{SID}/x"));
    let r = env.get(&env.public_host(TOKEN), "/x").send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    // The other machine's label leads to the other machine only.
    let r = env
        .get(&format!("s{SID}-{issued}.{DOMAIN}"), "/x")
        .bearer_auth(env.token("ada"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    // The directory lists the label.
    let r: Value = env
        .http
        .get(format!("{}/v1/machines/{}", env.base, env.machine))
        .bearer_auth(env.token("ada"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["share_label"], label);
}

#[tokio::test]
async fn forwarded_for_is_ignored_without_trusted_proxies() {
    let env = Env::start(Opts {
        limits: ShareLimits {
            per_ip_rps: 0.2,
            per_ip_burst: 3.0,
            per_machine_rps: 100.0,
            per_machine_burst: 100.0,
        },
        ..Opts::default()
    })
    .await;
    let host = env.public_host(TOKEN);
    let mut limited = false;
    for i in 0..8 {
        let r = env
            .get(&host, "/x")
            .header("x-forwarded-for", format!("192.0.2.{i}"))
            .send()
            .await
            .unwrap();
        limited |= r.status() == StatusCode::TOO_MANY_REQUESTS;
    }
    assert!(
        limited,
        "a client-chosen X-Forwarded-For must not pick the bucket"
    );
}

#[tokio::test]
async fn a_tcp_share_carries_raw_bytes_to_its_share_and_closes() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let env = Env::start(Opts {
        web: false,
        tcp_ports: Some((0, 0)),
        ..Opts::default()
    })
    .await;
    let url = format!("{}/v1/machines/{}/tcp-shares", env.base, env.machine);
    // Someone else cannot open a port on this computer.
    let r = env
        .http
        .post(&url)
        .bearer_auth(env.token("bob"))
        .json(&json!({"token": TOKEN, "target_port": 25565}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    // Admin ports are refused.
    let r = env
        .http
        .post(&url)
        .bearer_auth(env.token("ada"))
        .json(&json!({"token": TOKEN, "target_port": 25575}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let r = env
        .http
        .post(&url)
        .bearer_auth(env.token("ada"))
        .json(&json!({"token": TOKEN, "target_port": 25565, "service": "minecraft"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    let v: Value = r.json().await.unwrap();
    let port = allocated_port(&v);
    assert_eq!(v["address"], format!("tcp.relay.test:{port}"));
    assert!(v["srv_name"].as_str().unwrap().starts_with("mc-"), "{v}");
    // Bytes go through the relay, the computer's tunnel and back.
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    s.write_all(b"\x10\x00handshake").await.unwrap();
    let mut got = [0u8; 11];
    tokio::time::timeout(Duration::from_secs(10), s.read_exact(&mut got))
        .await
        .expect("echo in time")
        .unwrap();
    assert_eq!(&got, b"\x10\x00handshake");
    // Listed for the owner, with its connection.
    let l: Value = env
        .http
        .get(&url)
        .bearer_auth(env.token("ada"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(l["shares"][0]["port"], port);
    // Closing ends the port and the open connection.
    let r = env
        .http
        .delete(format!("{url}/{port}"))
        .bearer_auth(env.token("ada"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let mut buf = [0u8; 1];
    let n = tokio::time::timeout(Duration::from_secs(10), s.read(&mut buf))
        .await
        .expect("closed in time")
        .unwrap_or(0);
    assert_eq!(n, 0);
    assert!(tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .is_err());
    // The owner's audit log names both.
    let audit = env.relay.audit_kinds("ada");
    assert!(audit.iter().any(|k| k == "tcp_share_opened"), "{audit:?}");
    assert!(audit.iter().any(|k| k == "tcp_share_closed"), "{audit:?}");
}

#[tokio::test]
async fn a_tcp_share_holds_its_connection_cap_and_byte_rate() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let env = Env::start(Opts {
        web: false,
        tcp_ports: Some((0, 0)),
        tcp_caps: Some((2, 64 * 1024)),
        ..Opts::default()
    })
    .await;
    let r = env
        .http
        .post(format!(
            "{}/v1/machines/{}/tcp-shares",
            env.base, env.machine
        ))
        .bearer_auth(env.token("ada"))
        .json(&json!({"token": TOKEN, "target_port": 25565}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    let port = allocated_port(&r.json().await.unwrap());
    let echo = |mut s: tokio::net::TcpStream| async move {
        s.write_all(b"ping").await.unwrap();
        let mut got = [0u8; 4];
        tokio::time::timeout(Duration::from_secs(10), s.read_exact(&mut got))
            .await
            .expect("echo in time")
            .unwrap();
        assert_eq!(&got, b"ping");
        s
    };
    // Two connections are carried; a third is closed at once.
    let a = echo(
        tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap(),
    )
    .await;
    let b = echo(
        tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap(),
    )
    .await;
    let mut c = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let _ = c.write_all(b"ping").await;
    let mut buf = [0u8; 4];
    let n = tokio::time::timeout(Duration::from_secs(10), c.read(&mut buf))
        .await
        .expect("refused in time")
        .unwrap_or(0);
    assert_eq!(n, 0, "the third connection is over the cap");
    // One ends: room for another.
    drop(a);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut d = echo(
        tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap(),
    )
    .await;
    // The byte rate: 128 KiB echoed is 256 KiB through a 64 KiB/s budget
    // (one second of burst), so about 3 s, never instant.
    let data = vec![7u8; 128 * 1024];
    let start = std::time::Instant::now();
    let (mut r, mut w) = d.split();
    let send = async {
        w.write_all(&data).await.unwrap();
    };
    let recv = async {
        let mut got = vec![0u8; data.len()];
        tokio::time::timeout(Duration::from_secs(20), r.read_exact(&mut got))
            .await
            .expect("echo of 128 KiB in time")
            .unwrap();
        got
    };
    let (_, got) = tokio::join!(send, recv);
    assert_eq!(got, data);
    let took = start.elapsed();
    assert!(took >= Duration::from_millis(1500), "{took:?}");
    drop(b);
}

#[tokio::test]
async fn an_edge_carries_tcp_shares_for_its_token_only_and_checks_hosts_and_allowlists() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    const EDGE_TOKEN: &str = "edge-token-0123456789abcdef0123456789abcdef";
    let relay = Relay::new(RelayConfig {
        tokens: vec![EDGE_TOKEN.into()],
        tcp_shares: Some(cua_relay::tcp_shares::TcpShareConfig {
            ports: (0, 0),
            listen: std::net::IpAddr::from([127, 0, 0, 1]),
            public_host: "edge.example".into(),
            edge: true,
            ..cua_relay::tcp_shares::TcpShareConfig::default()
        }),
        ..RelayConfig::default()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let serving = relay.clone();
    tokio::spawn(async move {
        let _ = serving.serve(listener, std::future::pending()).await;
    });
    let stop = CancellationToken::new();
    let local = app().await;
    let machine = "edge-daemon-0123456789abcdef".to_string();
    let mut join = cua_relay::client::JoinConfig::new(
        base.replace("http://", "ws://"),
        EDGE_TOKEN.into(),
        machine.clone(),
        local,
    );
    join.heartbeat = Duration::from_secs(2);
    tokio::spawn(cua_relay::client::run(join, stop.clone()));
    for _ in 0..200 {
        if relay.machine_ids().contains(&machine) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let http = reqwest::Client::new();
    let url = format!("{base}/v1/machines/{machine}/tcp-shares");
    let body = json!({"token": TOKEN, "target_port": 25565, "service": "minecraft",
                      "check_host": true, "allow": ["127.0.0.0/8"]});
    // Without the edge's token: refused.
    let r = http
        .post(&url)
        .bearer_auth("wrong")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let r = http
        .post(&url)
        .bearer_auth(EDGE_TOKEN)
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = r.status();
    let body = r.text().await.unwrap();
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let port = allocated_port(&serde_json::from_str(&body).unwrap());

    // A connection that does not dial the share's host is dropped.
    let mut wrong = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    wrong
        .write_all(&handshake("someone-else.example", 25565))
        .await
        .unwrap();
    let mut b = [0u8; 1];
    let n = tokio::time::timeout(Duration::from_secs(10), wrong.read(&mut b))
        .await
        .expect("dropped in time")
        .unwrap_or(0);
    assert_eq!(n, 0);
    // The right host reaches the computer, handshake first.
    let mut right = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let hs = handshake("edge.example", 25565);
    right.write_all(&hs).await.unwrap();
    let mut got = vec![0u8; hs.len()];
    tokio::time::timeout(Duration::from_secs(10), right.read_exact(&mut got))
        .await
        .expect("echo in time")
        .unwrap();
    assert_eq!(got, hs);
    stop.cancel();
}

#[tokio::test]
async fn a_tcp_share_refuses_addresses_outside_its_allowlist() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let env = Env::start(Opts {
        web: false,
        tcp_ports: Some((0, 0)),
        ..Opts::default()
    })
    .await;
    let r = env
        .http
        .post(format!(
            "{}/v1/machines/{}/tcp-shares",
            env.base, env.machine
        ))
        .bearer_auth(env.token("ada"))
        .json(&json!({"token": TOKEN, "target_port": 7777, "allow": ["203.0.113.0/24"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    let port = allocated_port(&r.json().await.unwrap());
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let _ = s.write_all(b"hello").await;
    let mut b = [0u8; 1];
    let n = tokio::time::timeout(Duration::from_secs(10), s.read(&mut b))
        .await
        .expect("dropped in time")
        .unwrap_or(0);
    assert_eq!(n, 0, "127.0.0.1 is not in 203.0.113.0/24");
}

#[tokio::test]
async fn a_tcp_share_ends_its_connections_at_its_data_cap() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let env = Env::start(Opts {
        web: false,
        tcp_ports: Some((0, 0)),
        ..Opts::default()
    })
    .await;
    let r = env
        .http
        .post(format!(
            "{}/v1/machines/{}/tcp-shares",
            env.base, env.machine
        ))
        .bearer_auth(env.token("ada"))
        .json(&json!({"token": TOKEN, "target_port": 7777, "max_bytes": 8192}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    let port = allocated_port(&r.json().await.unwrap());
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    // Under the cap: carried.
    s.write_all(&[1u8; 1024]).await.unwrap();
    let mut got = vec![0u8; 1024];
    tokio::time::timeout(Duration::from_secs(10), s.read_exact(&mut got))
        .await
        .expect("echo in time")
        .unwrap();
    // Past it (16 KiB echoed is 32 KiB moved): the connection ends.
    let _ = s.write_all(&[2u8; 16 * 1024]).await;
    let mut rest = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut rest))
        .await
        .expect("closed in time");
    assert!(rest.len() < 16 * 1024, "the cap ended the connection");
    // And no new connection is carried.
    let mut t = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let _ = t.write_all(b"ping").await;
    let mut b = [0u8; 4];
    let n = tokio::time::timeout(Duration::from_secs(10), t.read(&mut b))
        .await
        .expect("refused in time")
        .unwrap_or(0);
    assert_eq!(n, 0, "over its data cap");
    // The view reports what moved and the cap.
    let v: serde_json::Value = env
        .http
        .post(format!(
            "{}/v1/machines/{}/tcp-shares/{port}/keepalive",
            env.base, env.machine
        ))
        .bearer_auth(env.token("ada"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["max_bytes"], 8192);
    assert!(v["bytes"].as_u64().unwrap() >= 8192, "{v}");
}

/// A computer cannot make the relay hold a message as large as it likes.
#[tokio::test]
async fn a_tcp_share_ends_a_connection_whose_computer_sends_an_oversized_message() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let env = Env::start(Opts {
        web: false,
        tcp_ports: Some((0, 0)),
        ..Opts::default()
    })
    .await;
    let r = env
        .http
        .post(format!(
            "{}/v1/machines/{}/tcp-shares",
            env.base, env.machine
        ))
        .bearer_auth(env.token("ada"))
        .json(&json!({"token": FLOOD_TOKEN, "target_port": 7777}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    let port = allocated_port(&r.json().await.unwrap());
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    s.write_all(b"hello").await.unwrap();
    let mut b = [0u8; 1];
    let n = tokio::time::timeout(Duration::from_secs(10), s.read(&mut b))
        .await
        .expect("ended in time")
        .unwrap_or(0);
    assert_eq!(n, 0, "nothing of the message was carried");
}

/// The client is gone and the computer takes nothing, so the copy between them
/// waits for ever. The computer's place in the stream budget used to wait
/// with it, until the computer left.
#[tokio::test]
async fn a_tcp_share_lets_go_of_a_client_that_left_while_its_computer_reads_nothing() {
    use tokio::io::AsyncWriteExt as _;
    let env = Env::start(Opts {
        web: false,
        tcp_ports: Some((0, 0)),
        tcp_caps: Some((8, 64 << 20)),
        ..Opts::default()
    })
    .await;
    let r = env
        .http
        .post(format!(
            "{}/v1/machines/{}/tcp-shares",
            env.base, env.machine
        ))
        .bearer_auth(env.token("ada"))
        .json(&json!({"token": DEAF_TOKEN, "target_port": 25565}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);
    let port = allocated_port(&r.json().await.unwrap());
    let streams = async || {
        let url = format!("{}/metrics", env.base);
        let text = env.http.get(url).send().await.unwrap().text().await;
        let text = text.unwrap();
        text.lines()
            .find_map(|l| l.strip_prefix("cua_relay_client_streams "))
            .unwrap()
            .parse::<u64>()
            .unwrap()
    };
    let mut client = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let pause = Duration::from_secs(1);
    while let Ok(sent) = tokio::time::timeout(pause, client.write_all(&[7; 16 << 10])).await {
        sent.unwrap();
    }
    assert_eq!(streams().await, 1);
    // Resets the connection.
    socket2::SockRef::from(&client)
        .set_linger(Some(Duration::ZERO))
        .unwrap();
    drop(client);
    let begun = std::time::Instant::now();
    while streams().await > 0 {
        assert!(begun.elapsed() < Duration::from_secs(40), "still held");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(env.relay.machine_ids().contains(&env.machine));
}

#[tokio::test]
async fn a_tcp_share_rejects_allocation_when_its_only_port_is_occupied() {
    let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let busy = occupied.local_addr().unwrap().port();
    let env = Env::start(Opts {
        web: false,
        tcp_ports: Some((busy, busy)),
        ..Opts::default()
    })
    .await;
    let url = format!("{}/v1/machines/{}/tcp-shares", env.base, env.machine);
    let r = env
        .http
        .post(&url)
        .bearer_auth(env.token("ada"))
        .json(&json!({"token": TOKEN, "target_port": 7777}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    let l: Value = env
        .http
        .get(&url)
        .bearer_auth(env.token("ada"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(l["shares"], json!([]));
    assert!(!env
        .relay
        .audit_kinds("ada")
        .iter()
        .any(|k| k == "tcp_share_opened"));
    drop(occupied);
}

/// A Minecraft Java handshake for `host`.
fn handshake(host: &str, port: u16) -> Vec<u8> {
    fn vi(mut v: u32, out: &mut Vec<u8>) {
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }
    let mut body = Vec::new();
    vi(0, &mut body);
    vi(767, &mut body);
    vi(host.len() as u32, &mut body);
    body.extend_from_slice(host.as_bytes());
    body.extend_from_slice(&port.to_be_bytes());
    vi(1, &mut body);
    let mut out = Vec::new();
    vi(body.len() as u32, &mut out);
    out.extend(body);
    out
}

/// The owner of a computer is an account, which need not be the token's
/// `sub` (`CUA_RELAY_ACCOUNT_CLAIM`).
#[tokio::test]
async fn an_owner_named_by_another_claim_opens_a_tcp_share() {
    let env = Env::start(Opts {
        web: false,
        tcp_ports: Some((0, 0)),
        account_claim: Some("email"),
        ..Opts::default()
    })
    .await;
    let url = format!("{}/v1/machines/{}/tcp-shares", env.base, env.machine);
    for (user, status) in [("bob", StatusCode::FORBIDDEN), ("ada", StatusCode::CREATED)] {
        let r = env
            .http
            .post(&url)
            .bearer_auth(env.token(user))
            .json(&json!({"token": TOKEN, "target_port": 25565}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), status, "{user}");
    }
}
