// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Integration tests for pinned CORS (`CUA_RELAY_CORS_ORIGINS`), the four
//! Cua Live companion phone RPC routes, and `GET /live/ws` WebSocket ticket
//! forwarding and revocation.

use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use cua_push::{MockProvider, PushHub, Registry};
use cua_relay::devices::{register_message, session_message, DevicePolicy};
use cua_relay::oidc::testing::FakeIssuer;
use cua_relay::oidc::{OidcConfig, OidcValidator};
use cua_relay::phone::{LIVE_COMPANION_METHODS, LIVE_COMPANION_WS_PATH};
use cua_relay::push_api::PushConfig;
use cua_relay::server::{CorsOrigins, Relay, RelayConfig};
use futures_util::{SinkExt as _, StreamExt as _};
use reqwest::StatusCode;
use ring::signature::KeyPair as _;
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::HeaderValue as WsHeaderValue;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

const ISSUER: &str = "https://auth.test/realms/cua";
const LIVE_ORIGIN: &str = "https://live.cua.ai";
const STAGING_ORIGIN: &str = "https://live.staging.cua.ai";
const EVIL_ORIGIN: &str = "https://evil.example";

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

fn b64() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
}

struct Device {
    pair: ring::signature::EcdsaKeyPair,
    id: String,
    client: &'static str,
    platform: &'static str,
}

impl Device {
    fn new(client: &'static str, platform: &'static str) -> Self {
        let rng = ring::rand::SystemRandom::new();
        let alg = &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING;
        let pkcs8 = ring::signature::EcdsaKeyPair::generate_pkcs8(alg, &rng).unwrap();
        let pair = ring::signature::EcdsaKeyPair::from_pkcs8(alg, pkcs8.as_ref(), &rng).unwrap();
        let id = cua_relay::devices::device_id(pair.public_key().as_ref());
        Self {
            pair,
            id,
            client,
            platform,
        }
    }

    fn sign(&self, message: &str) -> String {
        let rng = ring::rand::SystemRandom::new();
        b64().encode(self.pair.sign(&rng, message.as_bytes()).unwrap().as_ref())
    }
}

struct Env {
    base: String,
    issuer: FakeIssuer,
    http: reqwest::Client,
    stop: CancellationToken,
    relay: Relay,
}

impl Drop for Env {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

async fn start(cors: &str, phone_support: bool, phones: bool, host_domain: Option<&str>) -> Env {
    let issuer = FakeIssuer::new(ISSUER);
    let hub = Arc::new(PushHub::new(
        Registry::in_memory(),
        Arc::new(MockProvider::new()),
    ));
    let mut oidc = OidcConfig::new(ISSUER);
    oidc.authorized_parties = vec![
        "cua-cli".into(),
        "cua-spaces-mobile".into(),
        "cua-live-web".into(),
    ];
    let relay = Relay::new(RelayConfig {
        oidc: Some(Arc::new(OidcValidator::with_jwks(oidc, issuer.jwks()))),
        device_policy: DevicePolicy {
            grace_secs: 0,
            ..DevicePolicy::default()
        },
        push: phone_support.then(|| {
            PushConfig::new(hub)
                .with_phone_clients(vec!["cua-spaces-mobile".into(), "cua-live-web".into()])
                .with_phones(phones)
        }),
        cors_origins: CorsOrigins::parse(cors).unwrap(),
        host_domain: host_domain.map(str::to_owned),
        public_url: Some("https://relay.example".into()),
        ..RelayConfig::default()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let serving = relay.clone();
    tokio::spawn(async move {
        let _ = serving.serve(listener, std::future::pending()).await;
    });
    Env {
        base,
        issuer,
        http: reqwest::Client::new(),
        stop: CancellationToken::new(),
        relay,
    }
}

fn claims(assertion: &str) -> Value {
    let body = assertion.split('.').nth(1).expect("a JWT");
    serde_json::from_slice(&b64().decode(body).unwrap()).unwrap()
}

fn live_ticket(user: &str, device: Option<&str>, issued: Option<u64>) -> String {
    let exp = (std::time::SystemTime::now() + Duration::from_secs(60))
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let mut payload = json!({
        "s": "live.companion",
        "p": user,
        "e": exp,
        "n": "nonce-1",
    });
    if let Some(d) = device {
        payload["d"] = d.into();
    }
    if let Some(a) = issued {
        payload["a"] = a.into();
    }
    format!(
        "v1.{}.c2ln",
        b64().encode(serde_json::to_vec(&payload).unwrap())
    )
}

fn viewer_ticket(user: &str, device: &str) -> String {
    let exp = (std::time::SystemTime::now() + Duration::from_secs(120))
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let payload = json!({
        "s": "viewer",
        "p": format!("viewer:{user}"),
        "d": device,
        "e": exp,
        "n": "nonce-v",
    });
    format!(
        "v1.{}.c2ln",
        b64().encode(serde_json::to_vec(&payload).unwrap())
    )
}

impl Env {
    fn token(&self, user: &str, client: &str) -> String {
        self.issuer.token_for_client(
            user,
            Some(&format!("{user}@example.com")),
            "cua-relay",
            600,
            client,
        )
    }

    async fn enroll(&self, user: &str, d: &Device) -> String {
        self.issuer
            .set_auth_time(user, cua_relay::assertion::now_secs() as i64);
        let ts = cua_relay::assertion::now_secs();
        let r = self
            .http
            .post(format!("{}/v1/devices", self.base))
            .bearer_auth(self.token(user, d.client))
            .json(&json!({
                "public_key": b64().encode(d.pair.public_key().as_ref()),
                "name": "device",
                "platform": d.platform,
                "ts": ts,
                "sig": d.sign(&register_message(&d.id, ts)),
                "bootstrap": true,
            }))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success(), "register: {}", r.status());
        let r = self
            .http
            .post(format!("{}/v1/devices/session", self.base))
            .bearer_auth(self.token(user, d.client))
            .json(&json!({
                "device_id": d.id,
                "ts": ts,
                "sig": d.sign(&session_message(&d.id, ts)),
            }))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success(), "session: {}", r.status());
        let v: Value = r.json().await.unwrap();
        v["session"].as_str().unwrap().to_owned()
    }

    async fn machine(
        &self,
        owner: &str,
        owner_device: &Device,
        owner_session: &str,
        phone_support: bool,
    ) -> (String, Arc<AtomicUsize>) {
        let reached = Arc::new(AtomicUsize::new(0));
        let ws_count = reached.clone();
        let http_count = reached.clone();
        let app = axum::Router::new()
            .route(
                LIVE_COMPANION_WS_PATH,
                axum::routing::get(
                    move |h: axum::http::HeaderMap, ws: axum::extract::ws::WebSocketUpgrade| {
                        let count = ws_count.clone();
                        let origin = h
                            .get(axum::http::header::ORIGIN)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_owned();
                        let protocols = h
                            .get_all(axum::http::header::SEC_WEBSOCKET_PROTOCOL)
                            .iter()
                            .filter_map(|v| v.to_str().ok())
                            .collect::<Vec<_>>()
                            .join(", ");
                        async move {
                            count.fetch_add(1, Ordering::SeqCst);
                            ws.protocols(["cua.live.v1"])
                                .on_upgrade(move |mut socket| async move {
                                    let _ = socket
                                        .send(axum::extract::ws::Message::Text(
                                            json!({"origin": origin, "protocols": protocols})
                                                .to_string()
                                                .into(),
                                        ))
                                        .await;
                                    while let Some(Ok(msg)) = socket.recv().await {
                                        if socket.send(msg).await.is_err() {
                                            break;
                                        }
                                    }
                                })
                        }
                    },
                ),
            )
            .fallback(axum::routing::any(
                move |h: axum::http::HeaderMap, body: axum::body::Bytes| {
                    let count = http_count.clone();
                    async move {
                        count.fetch_add(1, Ordering::SeqCst);
                        let mut resp =
                            axum::response::IntoResponse::into_response(axum::Json(json!({
                                "assertion": h
                                    .get("x-cua-relay-assertion")
                                    .and_then(|v| v.to_str().ok())
                                    .unwrap_or(""),
                                "body": String::from_utf8_lossy(&body),
                            })));
                        // Upstream tries to forge permissive CORS headers and sends Vary.
                        let rh = resp.headers_mut();
                        rh.insert(
                            axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN,
                            axum::http::HeaderValue::from_static("*"),
                        );
                        rh.insert(
                            axum::http::header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
                            axum::http::HeaderValue::from_static("true"),
                        );
                        rh.insert(
                            axum::http::header::VARY,
                            axum::http::HeaderValue::from_static("Accept-Encoding"),
                        );
                        resp
                    }
                },
            ));
        let local = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = local.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(local, app).await;
        });
        let id = format!("live-{}", &uuid::Uuid::new_v4().simple().to_string()[..16]);
        let reg: Value = self
            .http
            .post(format!("{}/v1/machines", self.base))
            .bearer_auth(self.token(owner, owner_device.client))
            .header("x-cua-device-session", owner_session)
            .json(&json!({"id": id, "name": "studio"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let mut join = cua_relay::client::JoinConfig::new(
            self.base.replace("http://", "ws://"),
            reg["machine_token"].as_str().unwrap().to_owned(),
            id.clone(),
            local_addr,
        );
        join.heartbeat = Duration::from_secs(2);
        join.phone_support = phone_support;
        tokio::spawn(cua_relay::client::run(join, self.stop.clone()));
        for _ in 0..200 {
            if self.relay.machine_ids().contains(&id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(self.relay.machine_ids().contains(&id), "machine joined");
        (id, reached)
    }

    async fn connect_live_ws(
        &self,
        id: &str,
        protocol_header: Option<&str>,
        origin: Option<&str>,
    ) -> Result<(Ws, Option<String>), u16> {
        let url = format!(
            "{}/m/{id}{LIVE_COMPANION_WS_PATH}",
            self.base.replace("http://", "ws://")
        );
        let mut req = url.into_client_request().unwrap();
        if let Some(proto) = protocol_header {
            req.headers_mut().insert(
                "sec-websocket-protocol",
                WsHeaderValue::from_str(proto).unwrap(),
            );
        }
        if let Some(orig) = origin {
            req.headers_mut()
                .insert("origin", WsHeaderValue::from_str(orig).unwrap());
        }
        match tokio_tungstenite::connect_async(req).await {
            Ok((ws, resp)) => {
                let selected = resp
                    .headers()
                    .get("sec-websocket-protocol")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                Ok((ws, selected))
            }
            Err(tokio_tungstenite::tungstenite::Error::Http(r)) => Err(r.status().as_u16()),
            Err(e) => panic!("live ws connect: {e}"),
        }
    }
}

async fn raw_request(base: &str, method: &str, path: &str, headers: &str) -> (u16, String) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let addr = base.trim_start_matches("http://");
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nconnection: close\r\n{headers}content-length: 0\r\n\r\n"
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let text = String::from_utf8_lossy(&out).to_string();
    let (head, _) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    (status, head.to_string())
}

#[tokio::test]
async fn pinned_cors_allows_only_exact_origins_and_never_emits_credentials() {
    let cors = format!("{LIVE_ORIGIN}, {STAGING_ORIGIN}");
    let env = start(&cors, true, true, None).await;
    let computer = Device::new("cua-cli", "macos");
    let phone = Device::new("cua-live-web", "web");
    let cs = env.enroll("ada", &computer).await;
    let ps = env.enroll("ada", &phone).await;
    let (id, reached) = env.machine("ada", &computer, &cs, true).await;

    // Allowed origins receive exact ACAO, Vary: Origin, and no ACAC (including 401 errors).
    for origin in [LIVE_ORIGIN, STAGING_ORIGIN] {
        let r = env
            .http
            .get(format!("{}/v1/info", env.base))
            .header("origin", origin)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.headers()["access-control-allow-origin"], origin);
        assert_eq!(r.headers()["vary"], "Origin");
        assert!(!r.headers().contains_key("access-control-allow-credentials"));

        let unauth = env
            .http
            .get(format!("{}/v1/machines", env.base))
            .header("origin", origin)
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(unauth.headers()["access-control-allow-origin"], origin);
        assert_eq!(unauth.headers()["vary"], "Origin");
        assert!(!unauth
            .headers()
            .contains_key("access-control-allow-credentials"));
    }

    // Disallowed origins and missing Origin get no ACAO and no ACAC, still Vary: Origin.
    for bad in [
        EVIL_ORIGIN,
        "http://live.cua.ai",
        "https://live.cua.ai.evil.example",
        "https://sub.live.cua.ai",
        "https://LIVE.CUA.AI",
        "null",
    ] {
        let r = env
            .http
            .get(format!("{}/v1/info", env.base))
            .header("origin", bad)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(
            !r.headers().contains_key("access-control-allow-origin"),
            "{bad}"
        );
        assert!(!r.headers().contains_key("access-control-allow-credentials"));
        assert_eq!(r.headers()["vary"], "Origin");
    }

    let no_origin = env
        .http
        .get(format!("{}/v1/info", env.base))
        .send()
        .await
        .unwrap();
    assert!(!no_origin
        .headers()
        .contains_key("access-control-allow-origin"));
    assert_eq!(no_origin.headers()["vary"], "Origin");

    // Duplicate Origin headers are rejected even if one matches.
    let addr = env.base.trim_start_matches("http://");
    let (status, head) = raw_request(
        &env.base,
        "GET",
        "/v1/info",
        &format!("host: {addr}\r\norigin: {LIVE_ORIGIN}\r\norigin: {EVIL_ORIGIN}\r\n"),
    )
    .await;
    assert_eq!(status, 200);
    assert!(!head
        .to_ascii_lowercase()
        .contains("access-control-allow-origin:"));

    // Upstream machine's forged ACAO: * and ACAC: true are replaced/stripped; Vary is merged.
    let r = env
        .http
        .post(format!(
            "{}/m/{id}/cua.live.v1.LiveCompanion/Status",
            env.base
        ))
        .header("origin", LIVE_ORIGIN)
        .bearer_auth(env.token("ada", phone.client))
        .header("x-cua-device-session", &ps)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let acao: Vec<_> = r
        .headers()
        .get_all("access-control-allow-origin")
        .iter()
        .collect();
    assert_eq!(acao.len(), 1);
    assert_eq!(acao[0], LIVE_ORIGIN);
    assert!(!r.headers().contains_key("access-control-allow-credentials"));
    assert_eq!(r.headers()["vary"], "Accept-Encoding, Origin");

    let r_bad = env
        .http
        .post(format!(
            "{}/m/{id}/cua.live.v1.LiveCompanion/Status",
            env.base
        ))
        .header("origin", EVIL_ORIGIN)
        .bearer_auth(env.token("ada", phone.client))
        .header("x-cua-device-session", &ps)
        .send()
        .await
        .unwrap();
    assert_eq!(r_bad.status(), StatusCode::OK);
    assert!(!r_bad.headers().contains_key("access-control-allow-origin"));
    assert!(!r_bad
        .headers()
        .contains_key("access-control-allow-credentials"));
    assert_eq!(r_bad.headers()["vary"], "Accept-Encoding, Origin");

    // Preflights return strict per-route methods and allow headers for allowed origins.
    let before = reached.load(Ordering::SeqCst);
    for (path, expected_methods) in [
        ("/v1/info", "GET, OPTIONS"),
        ("/v1/machines", "GET, POST, PATCH, DELETE, OPTIONS"),
        ("/v1/machines/abc12345", "GET, POST, PATCH, DELETE, OPTIONS"),
        ("/v1/devices", "GET, POST, PATCH, DELETE, OPTIONS"),
        ("/v1/devices/session", "GET, POST, PATCH, DELETE, OPTIONS"),
        (
            "/v1/push/registrations/dev_1234",
            "GET, POST, PUT, PATCH, DELETE, OPTIONS",
        ),
        (
            &format!("/m/{id}/cua.live.v1.LiveCompanion/CreateTicket"),
            "POST, OPTIONS",
        ),
    ] {
        let r = env
            .http
            .request(reqwest::Method::OPTIONS, format!("{}{path}", env.base))
            .header("origin", LIVE_ORIGIN)
            .header("access-control-request-method", "POST")
            .header(
                "access-control-request-headers",
                "authorization, x-cua-device-session, content-type",
            )
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NO_CONTENT, "{path}");
        assert_eq!(r.headers()["access-control-allow-origin"], LIVE_ORIGIN);
        assert_eq!(
            r.headers()["access-control-allow-methods"],
            expected_methods,
            "{path}"
        );
        let allow_headers = r.headers()["access-control-allow-headers"]
            .to_str()
            .unwrap()
            .to_ascii_lowercase();
        for required in [
            "authorization",
            "x-cua-relay-authorization",
            "x-cua-device-session",
            "content-type",
        ] {
            assert!(
                allow_headers.contains(required),
                "{path}: missing {required} in {allow_headers}"
            );
        }
        assert!(!r.headers().contains_key("access-control-allow-credentials"));
        let vary = r.headers()["vary"].to_str().unwrap().to_ascii_lowercase();
        assert!(vary.contains("origin"), "{vary}");

        // Disallowed origin gets 403 and no CORS allow headers.
        let denied = env
            .http
            .request(reqwest::Method::OPTIONS, format!("{}{path}", env.base))
            .header("origin", EVIL_ORIGIN)
            .header("access-control-request-method", "POST")
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN, "{path}");
        assert!(!denied.headers().contains_key("access-control-allow-origin"));
        assert!(!denied
            .headers()
            .contains_key("access-control-allow-methods"));
        assert!(!denied
            .headers()
            .contains_key("access-control-allow-headers"));
        assert!(!denied
            .headers()
            .contains_key("access-control-allow-credentials"));
    }

    // Online and unknown machine ids produce identical preflight responses (no enumeration).
    let pre_unknown = env
        .http
        .request(
            reqwest::Method::OPTIONS,
            format!(
                "{}/m/unknown-machine-9/cua.live.v1.LiveCompanion/CreateTicket",
                env.base
            ),
        )
        .header("origin", LIVE_ORIGIN)
        .header("access-control-request-method", "POST")
        .send()
        .await
        .unwrap();
    assert_eq!(pre_unknown.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        pre_unknown.headers()["access-control-allow-origin"],
        LIVE_ORIGIN
    );
    assert_eq!(reached.load(Ordering::SeqCst), before);

    // Non-CORS routes (/healthz, unallowlisted LiveCompanion method) get no pinned CORS headers.
    let health = env
        .http
        .get(format!("{}/healthz", env.base))
        .header("origin", LIVE_ORIGIN)
        .send()
        .await
        .unwrap();
    assert!(!health.headers().contains_key("access-control-allow-origin"));

    let bad_rpc = env
        .http
        .request(
            reqwest::Method::OPTIONS,
            format!(
                "{}/m/{id}/cua.live.v1.LiveCompanion/agent.confirm",
                env.base
            ),
        )
        .header("origin", LIVE_ORIGIN)
        .header("access-control-request-method", "POST")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_rpc.status(), StatusCode::UNAUTHORIZED);
    assert!(!bad_rpc
        .headers()
        .contains_key("access-control-allow-origin"));

    // Existing sandboxed viewer preflight remains intact.
    let viewer = env
        .http
        .request(
            reqwest::Method::OPTIONS,
            format!(
                "{}/m/{id}/cua.env.v1.ComputerService/GetScreenSize",
                env.base
            ),
        )
        .header("origin", "null")
        .header("access-control-request-method", "POST")
        .header("access-control-request-headers", "x-cua-env-authorization")
        .send()
        .await
        .unwrap();
    assert_eq!(viewer.status(), StatusCode::NO_CONTENT);
    assert_eq!(viewer.headers()["access-control-allow-origin"], "*");
    assert_eq!(reached.load(Ordering::SeqCst), before);
}

#[tokio::test]
async fn cors_disabled_by_default_and_host_mode_preflight_works() {
    let default_env = start("", true, true, None).await;
    let r = default_env
        .http
        .get(format!("{}/v1/info", default_env.base))
        .header("origin", LIVE_ORIGIN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(!r.headers().contains_key("access-control-allow-origin"));
    assert!(!r.headers().contains_key("vary"));
    let opt = default_env
        .http
        .request(
            reqwest::Method::OPTIONS,
            format!("{}/v1/machines", default_env.base),
        )
        .header("origin", LIVE_ORIGIN)
        .send()
        .await
        .unwrap();
    assert_eq!(opt.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert!(!opt.headers().contains_key("access-control-allow-origin"));

    // Host-mode routing applies pinned CORS to <id>.<domain>/cua.live.v1.LiveCompanion/*.
    let host_env = start(LIVE_ORIGIN, true, true, Some("m.example.test")).await;
    let (status, head) = raw_request(
        &host_env.base,
        "OPTIONS",
        "/cua.live.v1.LiveCompanion/Status",
        &format!(
            "host: abc12345.m.example.test\r\norigin: {LIVE_ORIGIN}\r\naccess-control-request-method: POST\r\n"
        ),
    )
    .await;
    assert_eq!(status, 204, "{head}");
    let low = head.to_ascii_lowercase();
    assert!(
        low.contains(&format!("access-control-allow-origin: {LIVE_ORIGIN}")),
        "{head}"
    );
    assert!(
        low.contains("access-control-allow-methods: post, options"),
        "{head}"
    );
}

#[test]
fn cli_rejects_wildcard_cors_origins() {
    let out = Command::new(env!("CARGO_BIN_EXE_cua-relay"))
        .env_clear()
        .args(["--listen", "127.0.0.1:0"])
        .env("CUA_RELAY_TOKENS", "dummy-token")
        .env("CUA_RELAY_CORS_ORIGINS", "https://live.cua.ai,*")
        .output()
        .expect("run cua-relay");
    assert!(!out.status.success(), "wildcard must fail startup");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("CUA_RELAY_CORS_ORIGINS") && stderr.contains("wildcard"),
        "{stderr}"
    );
}

#[tokio::test]
async fn phone_allowlist_permits_only_the_four_live_companion_rpcs() {
    let env = start(LIVE_ORIGIN, true, true, None).await;
    let computer = Device::new("cua-cli", "macos");
    let pwa = Device::new("cua-live-web", "web");
    let cs = env.enroll("ada", &computer).await;
    let ps = env.enroll("ada", &pwa).await;
    let (id, reached) = env.machine("ada", &computer, &cs, true).await;

    // All four LiveCompanion RPCs succeed on POST, carry dcls=mobile, and keep JSON body intact.
    for path in LIVE_COMPANION_METHODS {
        let payload = r#"{"ttl_secs":60}"#;
        let r = env
            .http
            .post(format!("{}/m/{id}{path}", env.base))
            .bearer_auth(env.token("ada", pwa.client))
            .header("x-cua-device-session", &ps)
            .header("content-type", "application/json")
            .body(payload)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "POST {path}");
        let body: Value = r.json().await.unwrap();
        assert_eq!(body["body"], payload, "POST {path} body untouched");
        let c = claims(body["assertion"].as_str().unwrap());
        assert_eq!(c["dcls"], "mobile");
        assert_eq!(c["dev"], pwa.id);
        assert_eq!(c["acct"], "ada");
    }

    let before = reached.load(Ordering::SeqCst);
    // GET on the four RPCs, plus files, shell, terminal, agent.confirm, unknown paths,
    // and direct phone-bearer access to /live/ws are all refused at the relay.
    for (method, path) in [
        (reqwest::Method::GET, "/cua.live.v1.LiveCompanion/Status"),
        (
            reqwest::Method::GET,
            "/cua.live.v1.LiveCompanion/CreateTicket",
        ),
        (
            reqwest::Method::POST,
            "/cua.live.v1.LiveCompanion/agent.confirm",
        ),
        (reqwest::Method::POST, "/cua.live.v1.LiveCompanion/Confirm"),
        (reqwest::Method::POST, "/cua.live.v1.LiveCompanion/Start"),
        (reqwest::Method::POST, "/agent.confirm"),
        (reqwest::Method::GET, "/files?path=/etc/passwd"),
        (reqwest::Method::POST, "/files"),
        (reqwest::Method::POST, "/shell"),
        (reqwest::Method::GET, "/terminal"),
        (reqwest::Method::GET, LIVE_COMPANION_WS_PATH),
        (reqwest::Method::POST, "/cua.env.v1.ProcessService/Run"),
        (
            reqwest::Method::POST,
            "/cua.env.v1.FilesystemService/ReadFile",
        ),
        (reqwest::Method::GET, "/unknown"),
    ] {
        let r = env
            .http
            .request(method.clone(), format!("{}/m/{id}{path}", env.base))
            .bearer_auth(env.token("ada", pwa.client))
            .header("x-cua-device-session", &ps)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "{method} {path}");
    }
    assert_eq!(reached.load(Ordering::SeqCst), before);

    // A machine without x-cua-phone-support: 1 refuses LiveCompanion phone calls.
    let (old_id, old_reached) = env.machine("ada", &computer, &cs, false).await;
    let r = env
        .http
        .post(format!(
            "{}/m/{old_id}/cua.live.v1.LiveCompanion/CreateTicket",
            env.base
        ))
        .bearer_auth(env.token("ada", pwa.client))
        .header("x-cua-device-session", &ps)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    assert_eq!(old_reached.load(Ordering::SeqCst), 0);

    // A relay with phone support disabled refuses the phone entirely.
    let off = start(LIVE_ORIGIN, false, false, None).await;
    let off_pc = Device::new("cua-cli", "macos");
    let off_phone = Device::new("cua-spaces-mobile", "ios");
    let off_cs = off.enroll("ada", &off_pc).await;
    let off_ps = off.enroll("ada", &off_phone).await;
    let (off_id, off_reached) = off.machine("ada", &off_pc, &off_cs, true).await;
    let r = off
        .http
        .post(format!(
            "{}/m/{off_id}/cua.live.v1.LiveCompanion/Status",
            off.base
        ))
        .bearer_auth(off.token("ada", off_phone.client))
        .header("x-cua-device-session", &off_ps)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    assert_eq!(off_reached.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn live_ws_forwards_subprotocol_ticket_and_rejects_revoked_tickets() {
    let env = start(LIVE_ORIGIN, true, true, None).await;
    let computer = Device::new("cua-cli", "macos");
    let phone = Device::new("cua-live-web", "web");
    let other_phone = Device::new("cua-live-web", "web");
    let cs = env.enroll("ada", &computer).await;
    let _ps = env.enroll("ada", &phone).await;
    let _ops = env.enroll("ada", &other_phone).await;
    let (id, reached) = env.machine("ada", &computer, &cs, true).await;

    let iat = cua_relay::assertion::now_secs();
    let ticket = live_ticket("ada", Some(&phone.id), Some(iat));
    let other_ticket = live_ticket("ada", Some(&other_phone.id), Some(iat));
    let computer_ticket = live_ticket("ada", Some(&computer.id), Some(iat));

    // Missing ticket, empty token, and wrong-prefix token are rejected with 401.
    for bad_proto in [
        None,
        Some("cua.live.v1"),
        Some("cua.live.v1, cua.ticket."),
        Some(&format!("cua.live.v1, x-cua.ticket.{ticket}")),
    ] {
        let err = env
            .connect_live_ws(&id, bad_proto, Some(LIVE_ORIGIN))
            .await
            .unwrap_err();
        assert_eq!(err, 401, "{bad_proto:?}");
    }

    // Plain HTTP GET without Upgrade: websocket is rejected even with a ticket subprotocol.
    let plain = env
        .http
        .get(format!("{}/m/{id}{LIVE_COMPANION_WS_PATH}", env.base))
        .header(
            "sec-websocket-protocol",
            format!("cua.live.v1, cua.ticket.{ticket}"),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(plain.status(), StatusCode::UNAUTHORIZED);

    // A viewer header ticket cannot open /live/ws.
    let viewer = env
        .http
        .get(format!("{}/m/{id}{LIVE_COMPANION_WS_PATH}", env.base))
        .header(
            "x-cua-env-authorization",
            format!("Bearer {}", viewer_ticket("ada", &phone.id)),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(viewer.status(), StatusCode::FORBIDDEN);
    assert_eq!(reached.load(Ordering::SeqCst), 0);

    // Valid ticket upgrades, negotiates cua.live.v1 (never echoing the ticket), forwards Origin.
    let proto = format!("cua.live.v1, cua.ticket.{ticket}");
    let (mut ws, selected) = env
        .connect_live_ws(&id, Some(&proto), Some(LIVE_ORIGIN))
        .await
        .expect("live ws upgraded");
    assert_eq!(selected.as_deref(), Some("cua.live.v1"));
    let first = tokio::time::timeout(Duration::from_secs(2), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let info: Value = serde_json::from_str(first.to_text().unwrap()).unwrap();
    assert_eq!(info["origin"], LIVE_ORIGIN);
    assert!(info["protocols"]
        .as_str()
        .unwrap()
        .contains(&format!("cua.ticket.{ticket}")));

    ws.send(Message::Text("hello".into())).await.unwrap();
    let echo = tokio::time::timeout(Duration::from_secs(2), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(echo.to_text().unwrap(), "hello");

    // Machine without x-cua-phone-support: 1 refuses a phone-bound /live/ws ticket.
    let (old_id, old_reached) = env.machine("ada", &computer, &cs, false).await;
    assert_eq!(
        env.connect_live_ws(&old_id, Some(&proto), Some(LIVE_ORIGIN))
            .await
            .unwrap_err(),
        403
    );
    assert_eq!(old_reached.load(Ordering::SeqCst), 0);

    // Revoking the phone device rejects subsequent /live/ws upgrades with 403 and cuts the live socket.
    let rev = env
        .http
        .delete(format!("{}/v1/devices/{}", env.base, phone.id))
        .bearer_auth(env.token("ada", computer.client))
        .header("x-cua-device-session", &cs)
        .send()
        .await
        .unwrap();
    assert!(rev.status().is_success(), "{}", rev.status());

    let closed = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(item) = ws.next().await {
            if matches!(item, Ok(Message::Close(_)) | Err(_)) {
                return true;
            }
        }
        true
    })
    .await
    .unwrap_or(false);
    assert!(closed, "revoking phone closed active /live/ws stream");

    let before = reached.load(Ordering::SeqCst);
    assert_eq!(
        env.connect_live_ws(&id, Some(&proto), Some(LIVE_ORIGIN))
            .await
            .unwrap_err(),
        403
    );
    assert_eq!(
        reached.load(Ordering::SeqCst),
        before,
        "revoked phone ticket never reached machine"
    );

    // The other enrolled phone still works until revoke-phones runs.
    let other_proto = format!("cua.live.v1, cua.ticket.{other_ticket}");
    let (mut ws2, _) = env
        .connect_live_ws(&id, Some(&other_proto), Some(LIVE_ORIGIN))
        .await
        .expect("other phone still works");
    let _ = ws2.close(None).await;

    let rev_all = env
        .http
        .post(format!("{}/v1/devices/revoke-phones", env.base))
        .bearer_auth(env.token("ada", computer.client))
        .header("x-cua-device-session", &cs)
        .send()
        .await
        .unwrap();
    assert!(rev_all.status().is_success());
    let before = reached.load(Ordering::SeqCst);
    assert_eq!(
        env.connect_live_ws(&id, Some(&other_proto), Some(LIVE_ORIGIN))
            .await
            .unwrap_err(),
        403
    );
    assert_eq!(reached.load(Ordering::SeqCst), before);

    // The non-revoked computer's ticket still works.
    let pc_proto = format!("cua.live.v1, cua.ticket.{computer_ticket}");
    let (mut ws_pc, _) = env
        .connect_live_ws(&id, Some(&pc_proto), None)
        .await
        .expect("computer ticket still works");
    let _ = ws_pc.close(None).await;
}

#[tokio::test]
async fn live_ws_rejects_unshared_account_and_phones_off_tickets() {
    // Account-level grant revocation (unsharing a guest) blocks /live/ws before forwarding.
    let env = start(LIVE_ORIGIN, true, true, None).await;
    let ada_pc = Device::new("cua-cli", "macos");
    let bob_pc = Device::new("cua-cli", "macos");
    let ada_s = env.enroll("ada", &ada_pc).await;
    let bob_s = env.enroll("bob", &bob_pc).await;
    let (id, reached) = env.machine("ada", &ada_pc, &ada_s, true).await;

    let share = env
        .http
        .patch(format!("{}/v1/machines/{id}", env.base))
        .bearer_auth(env.token("ada", ada_pc.client))
        .header("x-cua-device-session", &ada_s)
        .json(&json!({"allow": ["bob@example.com"]}))
        .send()
        .await
        .unwrap();
    assert!(share.status().is_success(), "{}", share.status());

    // Record bob as seen on the machine.
    let probe = env
        .http
        .get(format!("{}/m/{id}/probe", env.base))
        .bearer_auth(env.token("bob", bob_pc.client))
        .header("x-cua-device-session", &bob_s)
        .send()
        .await
        .unwrap();
    assert_eq!(probe.status(), StatusCode::OK);

    let bob_ticket = live_ticket(
        "bob",
        Some(&bob_pc.id),
        Some(cua_relay::assertion::now_secs()),
    );
    let bob_proto = format!("cua.live.v1, cua.ticket.{bob_ticket}");
    let (mut ws, _) = env
        .connect_live_ws(&id, Some(&bob_proto), None)
        .await
        .expect("bob ticket works before unshare");
    let _ = ws.close(None).await;

    let unshare = env
        .http
        .patch(format!("{}/v1/machines/{id}", env.base))
        .bearer_auth(env.token("ada", ada_pc.client))
        .header("x-cua-device-session", &ada_s)
        .json(&json!({"allow": []}))
        .send()
        .await
        .unwrap();
    assert!(unshare.status().is_success());

    let before = reached.load(Ordering::SeqCst);
    assert_eq!(
        env.connect_live_ws(&id, Some(&bob_proto), None)
            .await
            .unwrap_err(),
        403
    );
    assert_eq!(reached.load(Ordering::SeqCst), before);

    // CUA_RELAY_PHONES=off blocks phone-bound /live/ws tickets while leaving computers working.
    let off = start(LIVE_ORIGIN, true, false, None).await;
    let pc = Device::new("cua-cli", "macos");
    let phone = Device::new("cua-live-web", "web");
    let pcs = off.enroll("ada", &pc).await;
    let _ps = off.enroll("ada", &phone).await;
    let (off_id, off_reached) = off.machine("ada", &pc, &pcs, true).await;
    let phone_ticket = live_ticket(
        "ada",
        Some(&phone.id),
        Some(cua_relay::assertion::now_secs()),
    );
    let phone_proto = format!("cua.live.v1, cua.ticket.{phone_ticket}");
    assert_eq!(
        off.connect_live_ws(&off_id, Some(&phone_proto), Some(LIVE_ORIGIN))
            .await
            .unwrap_err(),
        403
    );
    assert_eq!(off_reached.load(Ordering::SeqCst), 0);
}
