// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Security response headers, WebSocket 101 preservation, duplicate
//! "account token:" prefix removal, and JSON API error consistency.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::routing::get;
use axum::Router;
use cua_push::{MockProvider, PushHub, Registry};
use cua_relay::client::JoinConfig;
use cua_relay::devices::DevicePolicy;
use cua_relay::oidc::testing::FakeIssuer;
use cua_relay::oidc::{OidcConfig, OidcValidator};
use cua_relay::push_api::PushConfig;
use cua_relay::server::{CorsOrigins, Relay, RelayConfig};
use cua_relay::{CONNECT_PATH, MACHINE_ID_HEADER};
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::{self, Message as WsMessage};
use tokio_util::sync::CancellationToken;

const ISSUER: &str = "https://auth.test/realms/cua";
const STATIC_TOKEN: &str = "sec-hdr-static-token";
const ADMIN_TOKEN: &str = "sec-hdr-admin-token";
const ALLOWED_ORIGIN: &str = "https://app.example";
const ALLOWED_CLIENT: &str = "cua-cli";
const MACHINE_ID: &str = "sec-hdr-machine-1";

struct Env {
    base: String,
    http: reqwest::Client,
    issuer: FakeIssuer,
    relay: Relay,
    stop: CancellationToken,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for Env {
    fn drop(&mut self) {
        self.stop.cancel();
        for t in &self.tasks {
            t.abort();
        }
    }
}

async fn start(with_push: bool) -> Env {
    let issuer = FakeIssuer::new(ISSUER);
    let mut oidc_cfg = OidcConfig::new(ISSUER);
    oidc_cfg.authorized_parties = vec![ALLOWED_CLIENT.into()];
    let push = with_push.then(|| {
        PushConfig::new(Arc::new(PushHub::new(
            Registry::in_memory(),
            Arc::new(MockProvider::new()),
        )))
    });
    let relay = Relay::new(RelayConfig {
        tokens: vec![STATIC_TOKEN.into()],
        admin_token: Some(ADMIN_TOKEN.into()),
        oidc: Some(Arc::new(OidcValidator::with_jwks(oidc_cfg, issuer.jwks()))),
        device_enrollment: true,
        device_policy: DevicePolicy {
            grace_secs: 3600,
            ..DevicePolicy::default()
        },
        push,
        cors_origins: CorsOrigins::parse(ALLOWED_ORIGIN).unwrap(),
        ..RelayConfig::default()
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let serving = relay.clone();
    let relay_task = tokio::spawn(async move {
        let _ = serving.serve(listener, std::future::pending()).await;
    });
    Env {
        base,
        http: reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        issuer,
        relay,
        stop: CancellationToken::new(),
        tasks: vec![relay_task],
    }
}

async fn attach_machine(env: &mut Env) {
    let local = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local_addr = local.local_addr().unwrap();
    let app = Router::new()
        .route(
            "/spoof",
            get(|| async {
                let mut h = HeaderMap::new();
                h.insert(
                    header::X_CONTENT_TYPE_OPTIONS,
                    HeaderValue::from_static("evil"),
                );
                h.insert(
                    header::REFERRER_POLICY,
                    HeaderValue::from_static("unsafe-url"),
                );
                h.insert(
                    header::X_FRAME_OPTIONS,
                    HeaderValue::from_static("ALLOWALL"),
                );
                h.insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("public, max-age=120"),
                );
                (StatusCode::OK, h, "ok")
            }),
        )
        .route(
            "/cached-404",
            get(|| async {
                let mut h = HeaderMap::new();
                h.insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("public, max-age=120"),
                );
                (StatusCode::NOT_FOUND, h, "missing")
            }),
        )
        .route(
            "/ws",
            get(|ws: WebSocketUpgrade| async move {
                ws.on_upgrade(|mut socket| async move {
                    if let Some(Ok(Message::Text(text))) = socket.recv().await {
                        let _ = socket
                            .send(Message::Text(format!("echo:{text}").into()))
                            .await;
                    }
                })
            }),
        );
    env.tasks.push(tokio::spawn(async move {
        let _ = axum::serve(local, app).await;
    }));
    let config = JoinConfig::new(
        env.base.replace("http://", "ws://"),
        STATIC_TOKEN.into(),
        MACHINE_ID.into(),
        local_addr,
    );
    let stop = env.stop.clone();
    env.tasks.push(tokio::spawn(async move {
        let _ = cua_relay::client::session(&config, &stop).await;
    }));
    tokio::time::timeout(Duration::from_secs(5), async {
        while !env.relay.machine_ids().contains(&MACHINE_ID.to_string()) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("machine connected");
}

fn single_header<'a>(headers: &'a HeaderMap, name: &header::HeaderName, label: &str) -> &'a str {
    let vals: Vec<_> = headers.get_all(name).iter().collect();
    assert_eq!(vals.len(), 1, "{label}: expected 1 {name}, got {vals:?}");
    vals[0].to_str().unwrap()
}

fn assert_security_headers(headers: &HeaderMap, expected_cache: Option<&str>, label: &str) {
    assert_eq!(
        single_header(headers, &header::X_CONTENT_TYPE_OPTIONS, label),
        "nosniff",
        "{label}"
    );
    assert_eq!(
        single_header(headers, &header::REFERRER_POLICY, label),
        "no-referrer",
        "{label}"
    );
    assert_eq!(
        single_header(headers, &header::X_FRAME_OPTIONS, label),
        "DENY",
        "{label}"
    );
    if let Some(want_cc) = expected_cache {
        assert_eq!(
            single_header(headers, &header::CACHE_CONTROL, label),
            want_cc,
            "{label}"
        );
    }
}

fn tamper_signature(jwt: &str) -> String {
    let mut parts: Vec<&str> = jwt.split('.').collect();
    assert_eq!(parts.len(), 3);
    let mut sig = parts[2].as_bytes().to_vec();
    sig[0] = if sig[0] == b'A' { b'B' } else { b'A' };
    let bad = String::from_utf8(sig).unwrap();
    parts[2] = &bad;
    parts.join(".")
}

#[tokio::test]
async fn security_headers_present_across_statuses_and_routes() {
    let mut env = start(true).await;
    attach_machine(&mut env).await;
    let ada = env.issuer.token_for_client(
        "ada",
        Some("ada@example.com"),
        "cua-relay",
        600,
        ALLOWED_CLIENT,
    );

    // 204 /healthz
    let r = env
        .http
        .get(format!("{}/healthz", env.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert_security_headers(r.headers(), Some("no-store"), "204 /healthz");

    // 200 public + authenticated API + metrics + readyz
    for (label, req) in [
        ("200 /readyz", env.http.get(format!("{}/readyz", env.base))),
        (
            "200 /v1/info",
            env.http.get(format!("{}/v1/info", env.base)),
        ),
        (
            "200 /.well-known/jwks.json",
            env.http.get(format!("{}/.well-known/jwks.json", env.base)),
        ),
        (
            "200 /metrics",
            env.http
                .get(format!("{}/metrics", env.base))
                .bearer_auth(ADMIN_TOKEN),
        ),
        (
            "200 /v1/machines",
            env.http
                .get(format!("{}/v1/machines", env.base))
                .bearer_auth(&ada),
        ),
    ] {
        let r = req.send().await.unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{label}");
        assert_security_headers(r.headers(), Some("no-store"), label);
    }

    // 400 Bad Request (plain HTTP to WS connect + WS missing machine id + bad query)
    let r = env
        .http
        .get(format!("{}{CONNECT_PATH}", env.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_security_headers(r.headers(), Some("no-store"), "400 plain connect");

    let mut ws_req = format!("{}{CONNECT_PATH}", env.base.replace("http://", "ws://"))
        .into_client_request()
        .unwrap();
    ws_req.headers_mut().insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {STATIC_TOKEN}")).unwrap(),
    );
    match tokio_tungstenite::connect_async(ws_req).await {
        Err(tungstenite::Error::Http(resp)) => {
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            assert_security_headers(resp.headers(), Some("no-store"), "400 ws missing id");
        }
        other => panic!("expected 400 HTTP rejection, got {other:?}"),
    }

    // 401 Unauthorized across API, metrics, proxy, and WS connect
    for (label, req) in [
        (
            "401 /v1/machines",
            env.http.get(format!("{}/v1/machines", env.base)),
        ),
        (
            "401 /v1/devices",
            env.http.get(format!("{}/v1/devices", env.base)),
        ),
        (
            "401 /metrics",
            env.http.get(format!("{}/metrics", env.base)),
        ),
        (
            "401 /m/unknown/status",
            env.http.get(format!("{}/m/nonexistent-1/status", env.base)),
        ),
    ] {
        let r = req.send().await.unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{label}");
        assert_security_headers(r.headers(), Some("no-store"), label);
    }

    let mut ws_bad = format!("{}{CONNECT_PATH}", env.base.replace("http://", "ws://"))
        .into_client_request()
        .unwrap();
    ws_bad
        .headers_mut()
        .insert(MACHINE_ID_HEADER, HeaderValue::from_static("missing-box-1"));
    match tokio_tungstenite::connect_async(ws_bad).await {
        Err(tungstenite::Error::Http(resp)) => {
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
            assert_security_headers(resp.headers(), Some("no-store"), "401 ws connect");
        }
        other => panic!("expected 401 HTTP rejection, got {other:?}"),
    }

    // CORS preflight 204 (allowed) and 403 (disallowed)
    let r = env
        .http
        .request(
            reqwest::Method::OPTIONS,
            format!("{}/v1/machines", env.base),
        )
        .header(header::ORIGIN, ALLOWED_ORIGIN)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert_security_headers(r.headers(), Some("no-store"), "204 cors preflight");

    let r = env
        .http
        .request(
            reqwest::Method::OPTIONS,
            format!("{}/v1/machines", env.base),
        )
        .header(header::ORIGIN, "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    assert_security_headers(r.headers(), Some("no-store"), "403 cors preflight");
    assert!(r.bytes().await.unwrap().is_empty());

    // 404 Not Found
    for path in [
        "/nope",
        "/v1/does-not-exist",
        "/m/nonexistent-1/viewer/missing",
    ] {
        let r = env
            .http
            .get(format!("{}{path}", env.base))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{path}");
        assert_security_headers(r.headers(), Some("no-store"), path);
    }

    // Embedded viewer index is no-store; static JS asset preserves public max-age=300
    let idx = env
        .http
        .get(format!("{}/m/nonexistent-1/viewer/", env.base))
        .send()
        .await
        .unwrap();
    assert_eq!(idx.status(), StatusCode::OK);
    assert_security_headers(idx.headers(), Some("no-store"), "200 viewer/");

    let js = env
        .http
        .get(format!("{}/m/nonexistent-1/viewer/viewer.js", env.base))
        .send()
        .await
        .unwrap();
    assert_eq!(js.status(), StatusCode::OK);
    assert_security_headers(js.headers(), Some("public, max-age=300"), "200 viewer.js");

    // Forwarded machine response cannot weaken security headers; 200 Cache-Control
    // is preserved, while 404 Cache-Control is forced to no-store.
    let spoof = env
        .http
        .get(format!("{}/m/{MACHINE_ID}/spoof", env.base))
        .bearer_auth(STATIC_TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(spoof.status(), StatusCode::OK);
    assert_security_headers(spoof.headers(), Some("public, max-age=120"), "200 spoof");

    let miss = env
        .http
        .get(format!("{}/m/{MACHINE_ID}/cached-404", env.base))
        .bearer_auth(STATIC_TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(miss.status(), StatusCode::NOT_FOUND);
    assert_security_headers(miss.headers(), Some("no-store"), "404 cached-404");

    // Standby probe port (/healthz and 404)
    let probe_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let probe_base = format!("http://{}", probe_listener.local_addr().unwrap());
    let probe_task = tokio::spawn(cua_relay::handover::serve_health(probe_listener));
    let r = env
        .http
        .get(format!("{probe_base}/healthz"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert_security_headers(r.headers(), Some("no-store"), "standby 204 /healthz");
    let r = env
        .http
        .get(format!("{probe_base}/nope"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert_security_headers(r.headers(), Some("no-store"), "standby 404 /nope");
    probe_task.abort();
}

#[tokio::test]
async fn websocket_101_upgrades_are_unaffected() {
    let mut env = start(false).await;
    attach_machine(&mut env).await;

    // Direct machine tunnel WebSocket 101 omits the injected HTTP headers.
    let mut ws_req = format!("{}{CONNECT_PATH}", env.base.replace("http://", "ws://"))
        .into_client_request()
        .unwrap();
    ws_req.headers_mut().insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {STATIC_TOKEN}")).unwrap(),
    );
    ws_req.headers_mut().insert(
        MACHINE_ID_HEADER,
        HeaderValue::from_static("sec-hdr-machine-2"),
    );
    let (mut machine_ws, resp) = tokio_tungstenite::connect_async(ws_req)
        .await
        .expect("machine WS upgrade succeeded");
    assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);
    for forbidden in [
        header::X_CONTENT_TYPE_OPTIONS,
        header::REFERRER_POLICY,
        header::X_FRAME_OPTIONS,
        header::CACHE_CONTROL,
    ] {
        assert!(
            !resp.headers().contains_key(&forbidden),
            "101 upgrade unexpectedly carried {forbidden}"
        );
    }
    let _ = machine_ws.close(None).await;

    // Proxied client WebSocket 101 upgrades and exchanges frames cleanly.
    let mut client_req = format!("{}/m/{MACHINE_ID}/ws", env.base.replace("http://", "ws://"))
        .into_client_request()
        .unwrap();
    client_req.headers_mut().insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {STATIC_TOKEN}")).unwrap(),
    );
    let (mut client_ws, resp) = tokio_tungstenite::connect_async(client_req)
        .await
        .expect("proxied WS upgrade succeeded");
    assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);
    client_ws
        .send(WsMessage::Text("ping".into()))
        .await
        .unwrap();
    let reply = client_ws.next().await.unwrap().unwrap();
    assert_eq!(reply, WsMessage::Text("echo:ping".into()));
}

#[tokio::test]
async fn account_token_errors_never_duplicate_prefix_and_json_errors_stay_consistent() {
    let env = start(false).await;
    let ada = env.issuer.token_for_client(
        "ada",
        Some("ada@example.com"),
        "cua-relay",
        600,
        ALLOWED_CLIENT,
    );
    let bad_sig = tamper_signature(&ada);
    let expired = env.issuer.token_for_client(
        "ada",
        Some("ada@example.com"),
        "cua-relay",
        -120,
        ALLOWED_CLIENT,
    );
    let wrong_client = env.issuer.token_for_client(
        "ada",
        Some("ada@example.com"),
        "cua-relay",
        600,
        "other-app",
    );

    // 401 on /v1/machines and /v1/devices share {"error", "code": "unauthenticated"}
    // and never repeat "account token:".
    for path in ["/v1/machines", "/v1/devices"] {
        let missing = env
            .http
            .get(format!("{}{path}", env.base))
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED, "{path} missing");
        let body: Value = missing.json().await.unwrap();
        assert_eq!(body["code"], "unauthenticated", "{path}: {body}");
        assert_eq!(body["error"], "missing account token", "{path}: {body}");

        for (label, tok, expected) in [
            ("bad_sig", &bad_sig, "invalid or expired account token"),
            ("expired", &expired, "invalid or expired account token"),
            (
                "wrong_client",
                &wrong_client,
                "invalid account token: this client may not use this relay",
            ),
        ] {
            let r = env
                .http
                .get(format!("{}{path}", env.base))
                .bearer_auth(tok)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{path} {label}");
            let body: Value = r.json().await.unwrap();
            assert_eq!(body["code"], "unauthenticated", "{path} {label}: {body}");
            let err = body["error"].as_str().unwrap();
            assert_eq!(err, expected, "{path} {label}");
            assert!(!err.contains("InvalidSignature"), "{path} {label}: {err}");
            assert!(!err.contains("ExpiredSignature"), "{path} {label}: {err}");
            assert_eq!(
                err.matches("account token").count(),
                1,
                "{path} {label}: duplicate prefix in {err:?}"
            );
        }
    }

    // /v1/usage matches under `hosted` feature too.
    #[cfg(feature = "hosted")]
    {
        let r = env
            .http
            .get(format!("{}/v1/usage", env.base))
            .bearer_auth(&bad_sig)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        let body: Value = r.json().await.unwrap();
        assert_eq!(body["code"], "unauthenticated");
        assert_eq!(body["error"], "invalid or expired account token");
    }

    // Proxy route with bad account token does not duplicate "account token:" either.
    let reg = env
        .http
        .post(format!("{}/v1/machines", env.base))
        .bearer_auth(&ada)
        .json(&json!({"id": "acct-machine-1", "name": "box", "allow": ["bob@example.com"]}))
        .send()
        .await
        .unwrap();
    assert!(reg.status().is_success(), "register: {}", reg.status());

    let r = env
        .http
        .get(format!("{}/m/acct-machine-1/status", env.base))
        .bearer_auth(&bad_sig)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let text = r.text().await.unwrap();
    assert_eq!(text, "invalid or expired account token");
    assert_eq!(text.matches("account token").count(), 1);

    // 405 Method Not Allowed on a JSON API route returns JSON + preserves Allow.
    let r = env
        .http
        .delete(format!("{}/v1/info", env.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert!(r.headers().contains_key(header::ALLOW));
    assert_eq!(r.headers()[header::CONTENT_TYPE], "application/json");
    assert_security_headers(r.headers(), Some("no-store"), "405 /v1/info");
    let body: Value = r.json().await.unwrap();
    assert!(
        body["error"].as_str().is_some_and(|s| !s.is_empty()),
        "{body}"
    );

    // HEAD 405 stays bodyless with security headers.
    let r = env
        .http
        .head(format!("{}/v1/devices/approve", env.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_security_headers(
        r.headers(),
        Some("no-store"),
        "405 HEAD /v1/devices/approve",
    );
    assert!(r.bytes().await.unwrap().is_empty());

    // Authenticated extractor rejections (415, 422, 400) return JSON {"error": ...}.
    for (label, req, want_status) in [
        (
            "415 wrong content-type",
            env.http
                .post(format!("{}/v1/machines", env.base))
                .bearer_auth(&ada)
                .header(header::CONTENT_TYPE, "text/plain")
                .body("{}"),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ),
        (
            "422 missing field",
            env.http
                .post(format!("{}/v1/machines", env.base))
                .bearer_auth(&ada)
                .json(&json!({})),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "400 malformed json",
            env.http
                .post(format!("{}/v1/machines", env.base))
                .bearer_auth(&ada)
                .header(header::CONTENT_TYPE, "application/json")
                .body("{bad"),
            StatusCode::BAD_REQUEST,
        ),
        (
            "400 invalid query",
            env.http
                .get(format!("{}/v1/audit?limit=notanumber", env.base))
                .bearer_auth(&ada),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let r = req.send().await.unwrap();
        assert_eq!(r.status(), want_status, "{label}");
        assert_eq!(
            r.headers()[header::CONTENT_TYPE],
            "application/json",
            "{label}"
        );
        assert_security_headers(r.headers(), Some("no-store"), label);
        let body: Value = r.json().await.unwrap();
        assert!(
            body["error"].as_str().is_some_and(|s| !s.is_empty()),
            "{label}: {body}"
        );
    }

    // 403 on /v1/machines from api::error (without coded_error) still omits `code`
    // so cua-host does not append a `[code:...]` suffix to PermissionDenied.
    let bob = env.issuer.token_for_client(
        "bob",
        Some("bob@example.com"),
        "cua-relay",
        600,
        ALLOWED_CLIENT,
    );
    let r = env
        .http
        .delete(format!("{}/v1/machines/acct-machine-1", env.base))
        .bearer_auth(&bob)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let body: Value = r.json().await.unwrap();
    assert!(body["error"].is_string(), "{body}");
    assert!(body.get("code").is_none(), "unexpected code on 403: {body}");

    // Documented plain-text endpoints stay plain text (with security headers).
    let r = env
        .http
        .get(format!("{}/unknown-path", env.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert!(r.headers()[header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .starts_with("text/plain"));
    assert_security_headers(r.headers(), Some("no-store"), "404 /unknown-path");
}

#[tokio::test]
async fn push_event_rate_limit_includes_retry_after_header() {
    let env = start(true).await;
    let ada = env.issuer.token_for_client(
        "ada",
        Some("ada@example.com"),
        "cua-relay",
        600,
        ALLOWED_CLIENT,
    );

    let mut limited = None;
    for i in 0..(cua_relay::push_api::EVENTS_PER_WINDOW + 5) {
        let r = env
            .http
            .post(format!("{}/v1/push/events", env.base))
            .bearer_auth(&ada)
            .json(&json!({"id": format!("ev-{i}"), "kind": "task_failed"}))
            .send()
            .await
            .unwrap();
        if r.status() == StatusCode::TOO_MANY_REQUESTS {
            limited = Some(r);
            break;
        }
        assert_eq!(r.status(), StatusCode::OK, "event {i}");
    }
    let r = limited.expect("push event flood should hit 429");
    let retry_after: u64 = r
        .headers()
        .get(header::RETRY_AFTER)
        .expect("missing Retry-After header")
        .to_str()
        .unwrap()
        .parse()
        .expect("numeric Retry-After");
    assert!((1..=60).contains(&retry_after), "retry_after={retry_after}");
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["code"], "rate_limited");
    assert_eq!(body["error"], "too many events; try again in a minute");
}

#[tokio::test]
async fn oidc_jwks_failure_returns_sanitized_401_without_internal_urls() {
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let secret_jwks = format!("http://{closed}/internal-secret-jwks-path");
    let issuer = FakeIssuer::new(ISSUER);
    let mut oidc_cfg = OidcConfig::new(ISSUER);
    oidc_cfg.jwks_url = Some(secret_jwks.clone());
    oidc_cfg.authorized_parties = vec![ALLOWED_CLIENT.into()];
    let push = PushConfig::new(Arc::new(PushHub::new(
        Registry::in_memory(),
        Arc::new(MockProvider::new()),
    )));
    let relay = Relay::new(RelayConfig {
        oidc: Some(Arc::new(OidcValidator::new(oidc_cfg))),
        device_enrollment: true,
        device_policy: DevicePolicy {
            grace_secs: 3600,
            ..DevicePolicy::default()
        },
        push: Some(push),
        ..RelayConfig::default()
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let _ = relay.serve(listener, std::future::pending()).await;
    });

    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let token = issuer.token_for_client(
        "ada",
        Some("ada@example.com"),
        "cua-relay",
        600,
        ALLOWED_CLIENT,
    );

    for path in ["/v1/machines", "/v1/devices", "/v1/push"] {
        let r = http
            .get(format!("{base}{path}"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{path}");
        let body: Value = r.json().await.unwrap();
        assert_eq!(body["code"], "unauthenticated", "{path}: {body}");
        assert_eq!(
            body["error"], "invalid or expired account token",
            "{path}: {body}"
        );
        let raw = body.to_string();
        for forbidden in [
            secret_jwks.as_str(),
            "internal-secret-jwks-path",
            "127.0.0.1",
            "http://",
            "reqwest",
            "JWKS",
            "InvalidSignature",
            "ExpiredSignature",
        ] {
            assert!(!raw.contains(forbidden), "{path} leaked {forbidden}: {raw}");
        }
    }

    task.abort();
}

#[tokio::test]
async fn storage_500_responses_are_sanitized() {
    let dir = tempfile::tempdir().unwrap();
    let state_file = dir.path().join("machines.json");
    let issuer = FakeIssuer::new(ISSUER);
    let mut oidc_cfg = OidcConfig::new(ISSUER);
    oidc_cfg.authorized_parties = vec![ALLOWED_CLIENT.into()];
    let relay = Relay::new(RelayConfig {
        oidc: Some(Arc::new(OidcValidator::with_jwks(oidc_cfg, issuer.jwks()))),
        state_file: Some(state_file.clone()),
        device_enrollment: true,
        device_policy: DevicePolicy {
            grace_secs: 3600,
            ..DevicePolicy::default()
        },
        ..RelayConfig::default()
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let _ = relay.serve(listener, std::future::pending()).await;
    });

    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let ada = issuer.token_for_client(
        "ada",
        Some("ada@example.com"),
        "cua-relay",
        600,
        ALLOWED_CLIENT,
    );

    // Seed machine + spaces settings so their state files exist.
    let reg = http
        .post(format!("{base}/v1/machines"))
        .bearer_auth(&ada)
        .json(&json!({"id": "stor-box-1", "name": "box"}))
        .send()
        .await
        .unwrap();
    assert_eq!(reg.status(), StatusCode::CREATED);

    let set_spaces = http
        .put(format!("{base}/v1/spaces/settings"))
        .bearer_auth(&ada)
        .json(&json!({"default_space": "relay:stor-box-1", "fallback": [], "fallback_on": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(set_spaces.status(), StatusCode::OK);

    // Replace state files with non-empty directories so atomic rename fails with EISDIR/ENOTEMPTY.
    for path in [
        dir.path().join("machines.json"),
        dir.path().join("machines.spaces.json"),
        dir.path().join("machines.pairing.json"),
    ] {
        if path.exists() {
            std::fs::remove_file(&path).unwrap();
        }
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("block"), b"x").unwrap();
    }

    let checks = [
        (
            "POST /v1/machines",
            http.post(format!("{base}/v1/machines"))
                .bearer_auth(&ada)
                .json(&json!({"id": "stor-box-2", "name": "box2"}))
                .send()
                .await
                .unwrap(),
        ),
        (
            "PUT /v1/spaces/settings",
            http.put(format!("{base}/v1/spaces/settings"))
                .bearer_auth(&ada)
                .json(&json!({"default_space": "relay:stor-box-1", "fallback": [], "fallback_on": false}))
                .send()
                .await
                .unwrap(),
        ),
        (
            "POST /v1/pairing-codes",
            http.post(format!("{base}/v1/pairing-codes"))
                .bearer_auth(&ada)
                .json(&json!({}))
                .send()
                .await
                .unwrap(),
        ),
    ];

    for (label, resp) in checks {
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR, "{label}");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["error"], "internal server error", "{label}: {body}");
        let raw = body.to_string().to_ascii_lowercase();
        for forbidden in ["directory", "os error", "machines.", "permission", "rename"] {
            assert!(
                !raw.contains(forbidden),
                "{label} leaked {forbidden}: {raw}"
            );
        }
    }

    task.abort();
}
