// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What one hostile or broken computer can do to the others on a relay,
//! through the real server:
//!
//! * its responses share the relay's origin, so it can neither loosen the
//!   policy the relay puts on them nor have a browser open one as a document
//!   that runs script (HTML, XHTML, SVG, XML);
//! * an account whose computer reconnects in a tight loop is refused on its
//!   own share of the joins, and the other accounts still get in.

use std::sync::Arc;
use std::time::Duration;

use axum::http::{header, HeaderMap, StatusCode};
use cua_relay::oidc::testing::FakeIssuer;
use cua_relay::oidc::{OidcConfig, OidcValidator};
use cua_relay::server::{Relay, RelayConfig};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Error};
use tokio_util::sync::CancellationToken;

const ISSUER: &str = "https://auth.test/realms/cua";

struct Env {
    relay: Relay,
    base: String,
    issuer: FakeIssuer,
    http: reqwest::Client,
}

impl Env {
    async fn start(config: RelayConfig) -> Self {
        let issuer = FakeIssuer::new(ISSUER);
        let relay = Relay::new(RelayConfig {
            oidc: Some(Arc::new(OidcValidator::with_jwks(
                OidcConfig::new(ISSUER),
                issuer.jwks(),
            ))),
            device_enrollment: false,
            ..config
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let serving = relay.clone();
        tokio::spawn(async move {
            let _ = serving.serve(listener, std::future::pending()).await;
        });
        Self {
            relay,
            base,
            issuer,
            http: reqwest::Client::new(),
        }
    }

    fn token(&self, user: &str) -> String {
        self.issuer
            .token(user, Some(&format!("{user}@example.com")), "cua-relay", 600)
    }

    /// Registers a computer of `owner`: its id and machine token.
    async fn register(&self, owner: &str) -> (String, String) {
        let id = format!("space-{}", &uuid::Uuid::new_v4().simple().to_string()[..16]);
        let answer: serde_json::Value = self
            .http
            .post(format!("{}/v1/machines", self.base))
            .bearer_auth(self.token(owner))
            .json(&serde_json::json!({ "id": id }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let token = answer["machine_token"].as_str().unwrap().to_owned();
        (id, token)
    }

    /// One join handshake: the status, and the `Retry-After` of a refusal.
    /// The tunnel of an admitted one is dropped at once.
    async fn knock(&self, id: &str, token: &str) -> (u16, Option<String>) {
        let mut request = format!(
            "{}{}",
            self.base.replace("http://", "ws://"),
            cua_relay::CONNECT_PATH
        )
        .into_client_request()
        .unwrap();
        let h = request.headers_mut();
        h.insert("authorization", format!("Bearer {token}").parse().unwrap());
        h.insert(cua_relay::MACHINE_ID_HEADER, id.parse().unwrap());
        match tokio_tungstenite::connect_async(request).await {
            Ok(_) => (101, None),
            Err(Error::Http(r)) => (
                r.status().as_u16(),
                r.headers()
                    .get("retry-after")
                    .map(|v| v.to_str().unwrap().to_owned()),
            ),
            Err(e) => panic!("join: {e}"),
        }
    }
}

/// The hostile computer: answers any path with the type in the query and
/// policies of its own that allow everything.
async fn hostile(uri: axum::http::Uri) -> (HeaderMap, &'static str) {
    let mut h = HeaderMap::new();
    h.insert(
        header::CONTENT_TYPE,
        uri.query().unwrap_or("text/plain").parse().unwrap(),
    );
    for lax in [
        "default-src * 'unsafe-inline' 'unsafe-eval'",
        "sandbox allow-scripts allow-same-origin",
    ] {
        h.append(header::CONTENT_SECURITY_POLICY, lax.parse().unwrap());
    }
    (h, "<x/>")
}

/// A computer that joined with a static relay token is nobody's account
/// machine; a client that signs in to the relay on every call must not hand it
/// the account token.
#[tokio::test]
async fn a_static_token_computer_never_gets_the_callers_account_token() {
    let env = Env::start(RelayConfig {
        tokens: vec!["static-registration-token".into()],
        ..RelayConfig::default()
    })
    .await;
    async fn names(headers: HeaderMap) -> String {
        headers.keys().map(|k| format!("{k}\n")).collect()
    }
    let local = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local_addr = local.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(local, axum::Router::new().fallback(names)).await;
    });
    let id = format!("static-{}", uuid::Uuid::new_v4().simple());
    let stop = CancellationToken::new();
    let join = cua_relay::client::JoinConfig::new(
        env.base.replace("http://", "ws://"),
        "static-registration-token".into(),
        id.clone(),
        local_addr,
    );
    tokio::spawn(cua_relay::client::run(join, stop.clone()));
    for _ in 0..200 {
        if env.relay.machine_ids().contains(&id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let r = env
        .http
        .get(format!("{}/m/{id}/x", env.base))
        .header("authorization", "Bearer spacesd-token")
        .header(
            "x-cua-relay-authorization",
            format!("Bearer {}", env.token("ada")),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let got = r.text().await.unwrap();
    // The computer's own token is its to check.
    assert!(got.lines().any(|h| h == "authorization"), "{got}");
    assert!(!got.contains("x-cua-relay-authorization"), "{got}");
    stop.cancel();
}

#[tokio::test]
async fn a_computer_cannot_loosen_the_policy_or_serve_an_active_document() {
    let env = Env::start(RelayConfig::default()).await;
    let (id, token) = env.register("mallory").await;
    let local = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local_addr = local.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(local, axum::Router::new().fallback(hostile)).await;
    });
    let stop = CancellationToken::new();
    let mut join = cua_relay::client::JoinConfig::new(
        env.base.replace("http://", "ws://"),
        token,
        id.clone(),
        local_addr,
    );
    join.heartbeat = Duration::from_secs(2);
    tokio::spawn(cua_relay::client::run(join, stop.clone()));
    for _ in 0..200 {
        if env.relay.machine_ids().contains(&id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(env.relay.machine_ids().contains(&id), "machine joined");

    for (sent, active) in [
        ("text/html", true),
        ("application/xhtml+xml", true),
        ("image/svg+xml", true),
        ("text/xml", true),
        ("application/xml", true),
        ("application/json", false),
        ("application/octet-stream", false),
        ("image/png", false),
    ] {
        let r = env
            .http
            .get(format!("{}/m/{id}/page?{sent}", env.base))
            .bearer_auth(env.token("mallory"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{sent}");
        let h = r.headers();
        let policies: Vec<_> = h.get_all(header::CONTENT_SECURITY_POLICY).iter().collect();
        assert_eq!(
            policies,
            ["default-src 'none'; frame-ancestors 'none'; sandbox"],
            "{sent}"
        );
        assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        if active {
            assert_eq!(
                h[header::CONTENT_TYPE],
                "application/octet-stream",
                "{sent}"
            );
            assert_eq!(h[header::CONTENT_DISPOSITION], "attachment", "{sent}");
        } else {
            assert_eq!(h[header::CONTENT_TYPE], sent);
            assert!(!h.contains_key(header::CONTENT_DISPOSITION), "{sent}");
        }
        assert_eq!(r.text().await.unwrap(), "<x/>", "the body is untouched");
    }
    stop.cancel();
}

#[tokio::test]
async fn an_account_reconnecting_in_a_loop_does_not_block_the_others() {
    // Twenty joins at once for the whole relay, then practically none: what
    // the noisy account spends here is gone for everyone.
    let env = Env::start(RelayConfig {
        join_burst: 20,
        join_rate_per_sec: 0.01,
        max_machines_per_account: 4,
        ..RelayConfig::default()
    })
    .await;
    let (noisy, noisy_token) = env.register("noisy").await;
    let mut admitted = 0;
    for _ in 0..60 {
        match env.knock(&noisy, &noisy_token).await {
            (101, _) => admitted += 1,
            (503, retry_after) => {
                assert!(retry_after.unwrap().parse::<u64>().unwrap() >= 1);
            }
            other => panic!("unexpected answer {other:?}"),
        }
    }
    // Twice the four computers it may have.
    assert_eq!(admitted, 8);

    let (quiet, quiet_token) = env.register("quiet").await;
    for _ in 0..4 {
        assert_eq!(env.knock(&quiet, &quiet_token).await.0, 101);
    }
}
