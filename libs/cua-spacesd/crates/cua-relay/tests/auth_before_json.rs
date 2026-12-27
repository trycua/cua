// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Authentication extractors must run before request body, query, and typed
//! path deserialization on every authenticated HTTP route, so unauthenticated
//! requests receive 401 instead of 400/413/415/422 extractor errors.

use std::sync::Arc;

use base64::Engine as _;
use cua_push::{MockProvider, PushHub, Registry};
use cua_relay::assertion::now_secs;
use cua_relay::devices::{device_id, register_message, session_message, DevicePolicy};
use cua_relay::oidc::testing::FakeIssuer;
use cua_relay::oidc::{OidcConfig, OidcValidator};
use cua_relay::push_api::PushConfig;
use cua_relay::server::{Relay, RelayConfig};
use cua_relay::tcp_shares::TcpShareConfig;
use reqwest::{Method, StatusCode};
use ring::signature::KeyPair as _;
use serde_json::{json, Value};

const ISSUER: &str = "https://auth.test/realms/cua";
const SESSION_HEADER: &str = "x-cua-device-session";
#[cfg(feature = "hosted")]
const INTERNAL_TOKEN: &str = "internal-token-0123456789abcdef0123456789abcdef";

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn serve(config: RelayConfig) -> String {
    serve_relay(Relay::new(config)).await
}

async fn serve_relay(relay: Relay) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = relay.serve(listener, std::future::pending()).await;
    });
    base
}

fn full_config(issuer: &FakeIssuer, tcp_port: u16) -> RelayConfig {
    let mock = Arc::new(MockProvider::new());
    let hub = Arc::new(PushHub::new(Registry::in_memory(), mock));
    RelayConfig {
        oidc: Some(Arc::new(OidcValidator::with_jwks(
            OidcConfig::new(ISSUER),
            issuer.jwks(),
        ))),
        device_enrollment: true,
        device_policy: DevicePolicy {
            grace_secs: 0,
            ..DevicePolicy::default()
        },
        push: Some(PushConfig::new(hub)),
        tcp_shares: Some(TcpShareConfig {
            ports: (tcp_port, tcp_port),
            listen: std::net::IpAddr::from([127, 0, 0, 1]),
            public_host: "tcp.relay.test".into(),
            ..TcpShareConfig::default()
        }),
        #[cfg(feature = "hosted")]
        org_access: cua_relay::org_access::OrgAccessConfig {
            internal_token: Some(INTERNAL_TOKEN.into()),
            ..Default::default()
        },
        ..RelayConfig::default()
    }
}

async fn enroll(
    http: &reqwest::Client,
    base: &str,
    issuer: &FakeIssuer,
    sub: &str,
    email: &str,
) -> (String, String, String) {
    let ts = now_secs();
    issuer.set_auth_time(sub, ts as i64);
    let token = issuer.token(sub, Some(email), "cua-relay", 600);
    let rng = ring::rand::SystemRandom::new();
    let alg = &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING;
    let pkcs8 = ring::signature::EcdsaKeyPair::generate_pkcs8(alg, &rng).unwrap();
    let pair = ring::signature::EcdsaKeyPair::from_pkcs8(alg, pkcs8.as_ref(), &rng).unwrap();
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let id = device_id(pair.public_key().as_ref());
    let sign = |msg: &str| b64.encode(pair.sign(&rng, msg.as_bytes()).unwrap().as_ref());

    let r = http
        .post(format!("{base}/v1/devices"))
        .bearer_auth(&token)
        .json(&json!({
            "public_key": b64.encode(pair.public_key().as_ref()),
            "name": "laptop",
            "platform": "macos",
            "ts": ts,
            "sig": sign(&register_message(&id, ts)),
            "bootstrap": true,
        }))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "enroll device: {}", r.status());

    let r = http
        .post(format!("{base}/v1/devices/session"))
        .bearer_auth(&token)
        .json(&json!({
            "device_id": id,
            "ts": ts,
            "sig": sign(&session_message(&id, ts)),
        }))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "open session: {}", r.status());
    let v: Value = r.json().await.unwrap();
    let session = v["session"].as_str().unwrap().to_owned();
    (token, session, id)
}

async fn assert_unauth_401(http: &reqwest::Client, base: &str, routes: &[(Method, &str)]) {
    let cases: &[(&str, &str, &str)] = &[
        ("empty_object", "application/json", "{}"),
        ("malformed_json", "application/json", "{not-json"),
        ("empty_body", "application/json", ""),
        ("wrong_content_type", "text/plain", "{}"),
    ];
    for (method, path) in routes {
        for auth in [None, Some("not-a-jwt")] {
            for (label, content_type, payload) in cases {
                let mut req = http
                    .request(method.clone(), format!("{base}{path}"))
                    .header("content-type", *content_type)
                    .body(*payload);
                if let Some(tok) = auth {
                    req = req.bearer_auth(tok);
                }
                let resp = req.send().await.unwrap();
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                assert_eq!(
                    status,
                    StatusCode::UNAUTHORIZED,
                    "{method} {path} auth={auth:?} case={label}: got {status} body={text:?}"
                );
                assert!(
                    !text.contains("missing field") && !text.contains("deserialize"),
                    "{method} {path} auth={auth:?} case={label}: leaked parser error {text:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn unauthenticated_requests_return_401_before_parsing_body_or_query() {
    use tower::ServiceExt as _;

    let issuer = FakeIssuer::new(ISSUER);
    let relay = Relay::new(full_config(&issuer, free_port()));
    let base = serve_relay(relay.clone()).await;
    let http = reqwest::Client::new();

    let routes = [
        (Method::POST, "/v1/machines"),
        (Method::PATCH, "/v1/machines/machine-0001"),
        (Method::POST, "/v1/devices"),
        (Method::POST, "/v1/devices/session"),
        (Method::POST, "/v1/devices/approve"),
        (Method::PATCH, "/v1/devices/dev_00000001"),
        (Method::PUT, "/v1/push/registrations/dev_00000001"),
        (Method::PUT, "/v1/push/preferences"),
        (Method::PATCH, "/v1/push/preferences"),
        (Method::POST, "/v1/push/events"),
        (Method::POST, "/v1/pairing-codes"),
        (Method::PUT, "/v1/spaces/settings"),
        (Method::POST, "/v1/machines/machine-0001/tcp-shares"),
        (Method::POST, "/v1/pool/lease"),
        (Method::POST, "/v1/pool/release"),
        (Method::POST, "/v1/pool/log"),
        (Method::PUT, "/v1/pool/snapshot"),
        (Method::POST, "/v1/pool/rpc"),
        (Method::POST, "/v1/pool/rpc/take"),
        (Method::POST, "/v1/pool/rpc/reply"),
        (Method::POST, "/v1/pool/member"),
        (Method::PUT, "/v1/pool/keys"),
    ];
    assert_unauth_401(&http, &base, &routes).await;

    // Pending deletions ack requires a computer bearer token and rejects
    // missing tokens with 401 regardless of body payload.
    for (ct, body) in [("application/json", "{}"), ("application/json", "{bad")] {
        let r = http
            .post(format!(
                "{base}/v1/machines/machine-0001/pending-deletions/space-0001/ack"
            ))
            .header("content-type", ct)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }

    // Populated unauthenticated POST bodies must still return 401 and create nothing.
    for (path, body) in [
        (
            "/v1/machines",
            json!({"id": "machine-unauth-01", "name": "nope"}),
        ),
        (
            "/v1/devices/session",
            json!({"device_id": "dev_00000001", "ts": 1, "sig": "AAAA"}),
        ),
        ("/v1/devices/approve", json!({"code": "ABCD-EFGH"})),
    ] {
        let r = http
            .post(format!("{base}{path}"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "POST {path}");
    }

    // Invalid pairing code fails with 401 before JSON deserialization.
    for body in ["{}", "{bad"] {
        let r = http
            .post(format!("{base}/v1/machines"))
            .bearer_auth("cpc_0000-0000-0000")
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }

    // Bodies above the 8 KiB route limit must still get 401, not 413. Use
    // router oneshot so an early 401 does not race the client's socket write.
    let huge = vec![b'x'; 32 * 1024];
    for (method, path) in [
        (axum::http::Method::PUT, "/v1/push/preferences"),
        (axum::http::Method::PUT, "/v1/spaces/settings"),
        (axum::http::Method::POST, "/v1/pool/lease"),
    ] {
        let req = axum::http::Request::builder()
            .method(method.clone())
            .uri(path)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(huge.clone()))
            .unwrap();
        let resp = relay.router().oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::UNAUTHORIZED,
            "{method} {path}"
        );
    }

    // Invalid query strings and typed path segments must get 401, not 400.
    for (method, path) in [
        (Method::GET, "/v1/audit?limit=notanumber"),
        (Method::GET, "/v1/pool/log?after=notanumber"),
        (Method::DELETE, "/v1/machines/machine-0001?spaces=bogus"),
        (
            Method::DELETE,
            "/v1/machines/machine-0001/tcp-shares/notaport",
        ),
        (
            Method::POST,
            "/v1/machines/machine-0001/tcp-shares/notaport/keepalive",
        ),
    ] {
        let r = http
            .request(method.clone(), format!("{base}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{method} {path}");
    }

    // Verify the unauthenticated machine registration did not persist anything.
    let (token, session, _) = enroll(&http, &base, &issuer, "ada", "ada@example.com").await;
    let listed: Value = http
        .get(format!("{base}/v1/machines"))
        .bearer_auth(&token)
        .header(SESSION_HEADER, &session)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed["machines"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn authenticated_requests_preserve_json_validation_and_success() {
    let issuer = FakeIssuer::new(ISSUER);
    let base = serve(full_config(&issuer, free_port())).await;
    let http = reqwest::Client::new();
    let (token, session, dev_id) = enroll(&http, &base, &issuer, "ada", "ada@example.com").await;

    let send = |method: Method, path: &str, ct: &'static str, body: &'static str| {
        http.request(method, format!("{base}{path}"))
            .bearer_auth(&token)
            .header(SESSION_HEADER, &session)
            .header("content-type", ct)
            .body(body)
            .send()
    };

    // Routes with required fields still return 422 on `{}` when authenticated.
    for (method, path) in [
        (Method::POST, "/v1/machines".to_owned()),
        (Method::POST, "/v1/devices".to_owned()),
        (Method::POST, "/v1/devices/session".to_owned()),
        (Method::PATCH, format!("/v1/devices/{dev_id}")),
        (Method::PUT, format!("/v1/push/registrations/{dev_id}")),
        (Method::POST, "/v1/push/events".to_owned()),
        (
            Method::POST,
            "/v1/machines/machine-0001/tcp-shares".to_owned(),
        ),
        (Method::POST, "/v1/pool/release".to_owned()),
        (Method::POST, "/v1/pool/log".to_owned()),
        (Method::PUT, "/v1/pool/snapshot".to_owned()),
        (Method::POST, "/v1/pool/rpc".to_owned()),
        (Method::POST, "/v1/pool/rpc/take".to_owned()),
        (Method::POST, "/v1/pool/rpc/reply".to_owned()),
        (Method::POST, "/v1/pool/member".to_owned()),
        (Method::PUT, "/v1/pool/keys".to_owned()),
    ] {
        let r = send(method.clone(), &path, "application/json", "{}")
            .await
            .unwrap();
        assert_eq!(
            r.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{method} {path}"
        );
    }

    // Routes whose fields all default still return 422 on wrong JSON type.
    for (method, path, body) in [
        (Method::POST, "/v1/devices/approve", r#"{"code": 123}"#),
        (Method::PATCH, "/v1/machines/machine-0001", "123"),
        (Method::PUT, "/v1/push/preferences", "123"),
        (Method::PATCH, "/v1/push/preferences", "123"),
        (Method::POST, "/v1/pairing-codes", r#"{"ttl_secs": "soon"}"#),
        (Method::PUT, "/v1/spaces/settings", r#"{"fallback_on": 1}"#),
        (Method::POST, "/v1/pool/lease", r#"{"epoch": "one"}"#),
    ] {
        let r = send(method.clone(), path, "application/json", body)
            .await
            .unwrap();
        assert_eq!(
            r.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{method} {path}"
        );
    }

    // Authenticated malformed JSON, empty body, and wrong content type keep 400/415.
    for path in ["/v1/machines", "/v1/devices/approve"] {
        assert_eq!(
            send(Method::POST, path, "application/json", "{bad")
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST,
            "malformed POST {path}"
        );
        assert_eq!(
            send(Method::POST, path, "application/json", "")
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST,
            "empty POST {path}"
        );
        assert_eq!(
            send(Method::POST, path, "text/plain", "{}")
                .await
                .unwrap()
                .status(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "text/plain POST {path}"
        );
    }

    // Authenticated invalid query strings keep 400.
    assert_eq!(
        send(
            Method::GET,
            "/v1/audit?limit=notanumber",
            "application/json",
            ""
        )
        .await
        .unwrap()
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        send(
            Method::DELETE,
            "/v1/machines/machine-0001?spaces=bogus",
            "application/json",
            ""
        )
        .await
        .unwrap()
        .status(),
        StatusCode::BAD_REQUEST
    );

    // Valid authenticated requests succeed.
    let r = http
        .post(format!("{base}/v1/machines"))
        .bearer_auth(&token)
        .header(SESSION_HEADER, &session)
        .json(&json!({"id": "machine-auth-01", "name": "Box"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);

    let minted: Value = http
        .post(format!("{base}/v1/pairing-codes"))
        .bearer_auth(&token)
        .header(SESSION_HEADER, &session)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let code = minted["code"].as_str().unwrap();

    // A valid pairing code paired with invalid JSON gets 422 without spending the code.
    let r = http
        .post(format!("{base}/v1/machines"))
        .bearer_auth(format!("cpc_{code}"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let r = http
        .post(format!("{base}/v1/machines"))
        .bearer_auth(format!("cpc_{code}"))
        .json(&json!({"id": "machine-pair-01", "name": "Paired"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);

    assert_eq!(
        send(Method::POST, "/v1/pool/lease", "application/json", "{}")
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        send(Method::PUT, "/v1/spaces/settings", "application/json", "{}")
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn revoking_minting_device_while_register_body_stalls_returns_401() {
    use std::convert::Infallible;
    use std::future::Future as _;
    use std::pin::Pin;
    use std::task::Poll;
    use std::time::Duration;

    use bytes::Bytes;
    use http_body_util::BodyExt as _;
    use tower::ServiceExt as _;

    let issuer = FakeIssuer::new(ISSUER);
    let relay = Relay::new(full_config(&issuer, free_port()));
    let base = serve_relay(relay.clone()).await;
    let http = reqwest::Client::new();

    // Enroll the minting device and a second device used to revoke it and inspect state.
    let (token, minter_session, minter_id) =
        enroll(&http, &base, &issuer, "ada", "ada@example.com").await;
    let (_, observer_session, observer_id) =
        enroll(&http, &base, &issuer, "ada", "ada@example.com").await;
    assert_ne!(minter_id, observer_id);

    let minted: Value = http
        .post(format!("{base}/v1/pairing-codes"))
        .bearer_auth(&token)
        .header(SESSION_HEADER, &minter_session)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let code_id = minted["id"].as_str().unwrap().to_owned();
    let code = minted["code"].as_str().unwrap().to_owned();

    // Stream a partial POST /v1/machines body and stall after Axum passes
    // RegisterCaller and begins reading Json<RegisterBody>.
    let (body_stalled_tx, body_stalled_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, mut release_rx) = tokio::sync::oneshot::channel::<Bytes>();
    let mut first_chunk = Some(Bytes::from_static(br#"{"id":"machine-stalled-01","#));
    let mut body_stalled_tx = Some(body_stalled_tx);
    let mut done = false;
    let stream = futures_util::stream::poll_fn(move |cx| {
        if done {
            return Poll::Ready(None);
        }
        if let Some(chunk) = first_chunk.take() {
            return Poll::Ready(Some(Ok::<Bytes, Infallible>(chunk)));
        }
        if let Some(tx) = body_stalled_tx.take() {
            let _ = tx.send(());
        }
        match Pin::new(&mut release_rx).poll(cx) {
            Poll::Ready(Ok(chunk)) => {
                done = true;
                Poll::Ready(Some(Ok::<Bytes, Infallible>(chunk)))
            }
            Poll::Ready(Err(_)) => {
                done = true;
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    });

    let req = axum::http::Request::builder()
        .method(axum::http::Method::POST)
        .uri("/v1/machines")
        .header("authorization", format!("Bearer cpc_{code}"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from_stream(stream))
        .unwrap();
    let register_task = tokio::spawn(relay.router().oneshot(req));

    // Confirm RegisterCaller passed and Json extraction is stalled mid-body.
    tokio::time::timeout(Duration::from_secs(5), body_stalled_rx)
        .await
        .expect("register did not start reading body")
        .expect("body dropped before stalling");
    assert!(!register_task.is_finished());

    // Revoke the minting device while the request body is still incomplete.
    let revoke_resp = http
        .delete(format!("{base}/v1/devices/{minter_id}"))
        .bearer_auth(&token)
        .header(SESSION_HEADER, &observer_session)
        .send()
        .await
        .unwrap();
    assert!(
        revoke_resp.status().is_success(),
        "revoke minter: {}",
        revoke_resp.status()
    );

    // Finish delivering the JSON body and verify the spend-time check rejects it.
    release_tx
        .send(Bytes::from_static(br#""name":"Stalled"}"#))
        .expect("register task stopped waiting for body");

    let resp = tokio::time::timeout(Duration::from_secs(5), register_task)
        .await
        .expect("register task timed out")
        .unwrap()
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::UNAUTHORIZED);
    let body_bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body_json: Value = serde_json::from_slice(&body_bytes).unwrap();
    assert_eq!(
        body_json["error"],
        cua_relay::pairing::PairingError::Invalid.to_string()
    );

    // The pairing code must stay unspent and the machine must not be registered.
    let codes: Value = http
        .get(format!("{base}/v1/pairing-codes"))
        .bearer_auth(&token)
        .header(SESSION_HEADER, &observer_session)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let entry = codes["codes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"].as_str() == Some(code_id.as_str()))
        .expect("minted pairing code still listed");
    assert_eq!(entry["state"].as_str(), Some("active"));
    assert!(entry.get("used_at").is_none_or(Value::is_null));
    assert!(entry.get("machine").is_none_or(Value::is_null));

    let machines: Value = http
        .get(format!("{base}/v1/machines"))
        .bearer_auth(&token)
        .header(SESSION_HEADER, &observer_session)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(machines["machines"].as_array().unwrap().len(), 0);

    // A fresh request with the same code is rejected before reading the body.
    let retry = http
        .post(format!("{base}/v1/machines"))
        .bearer_auth(format!("cpc_{code}"))
        .header("content-type", "application/json")
        .body("{bad")
        .send()
        .await
        .unwrap();
    assert_eq!(retry.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn disabled_features_and_edge_tcp_reject_before_json() {
    let issuer = FakeIssuer::new(ISSUER);
    let disabled_base = serve(RelayConfig {
        oidc: Some(Arc::new(OidcValidator::with_jwks(
            OidcConfig::new(ISSUER),
            issuer.jwks(),
        ))),
        ..RelayConfig::default()
    })
    .await;
    let http = reqwest::Client::new();
    for (method, path) in [
        (Method::POST, "/v1/push/events"),
        (Method::POST, "/v1/machines/machine-0001/tcp-shares"),
    ] {
        let r = http
            .request(method.clone(), format!("{disabled_base}{path}"))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{method} {path}");
    }

    const EDGE_TOKEN: &str = "edge-token-0123456789abcdef0123456789abcdef";
    let port = free_port();
    let edge_base = serve(RelayConfig {
        tokens: vec![EDGE_TOKEN.into()],
        tcp_shares: Some(TcpShareConfig {
            ports: (port, port),
            listen: std::net::IpAddr::from([127, 0, 0, 1]),
            public_host: "edge.relay.test".into(),
            edge: true,
            ..TcpShareConfig::default()
        }),
        ..RelayConfig::default()
    })
    .await;
    assert_unauth_401(
        &http,
        &edge_base,
        &[(Method::POST, "/v1/machines/machine-0001/tcp-shares")],
    )
    .await;
    assert_eq!(
        http.delete(format!(
            "{edge_base}/v1/machines/machine-0001/tcp-shares/notaport"
        ))
        .send()
        .await
        .unwrap()
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        http.post(format!("{edge_base}/v1/machines/machine-0001/tcp-shares"))
            .bearer_auth(EDGE_TOKEN)
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[cfg(feature = "hosted")]
#[tokio::test]
async fn hosted_routes_reject_before_parsing_body_or_query() {
    use tower::ServiceExt as _;

    let issuer = FakeIssuer::new(ISSUER);
    let relay = Relay::new(full_config(&issuer, free_port()));
    let base = serve_relay(relay.clone()).await;
    let http = reqwest::Client::new();

    let team_routes = [
        (Method::POST, "/v1/teams"),
        (Method::POST, "/v1/teams/join"),
        (Method::PATCH, "/v1/teams/team-0001"),
        (Method::POST, "/v1/teams/team-0001/invites"),
        (Method::PATCH, "/v1/teams/team-0001/members/user-0001"),
        (Method::POST, "/v1/teams/team-0001/machines"),
    ];
    assert_unauth_401(&http, &base, &team_routes).await;
    assert_eq!(
        http.get(format!("{base}/v1/teams/team-0001/audit?limit=bad"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // Internal routes check auth before reading a body past Axum's 2 MiB default
    // limit. Use router oneshot so an early 401/404 does not race an HTTP/1.1
    // client's multi-megabyte socket write.
    let huge = vec![b'a'; 3 * 1024 * 1024];
    for auth in [None, Some("wrong-internal-token")] {
        let mut builder = axum::http::Request::builder()
            .method(axum::http::Method::POST)
            .uri("/internal/v1/membership-changed")
            .header("content-type", "application/json");
        if let Some(tok) = auth {
            builder = builder.header("authorization", format!("Bearer {tok}"));
        }
        let req = builder.body(axum::body::Body::from(huge.clone())).unwrap();
        let resp = relay.router().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::UNAUTHORIZED);
    }
    let proxied = axum::http::Request::builder()
        .method(axum::http::Method::POST)
        .uri("/internal/v1/membership-changed")
        .header("x-forwarded-for", "203.0.113.1")
        .header("authorization", format!("Bearer {INTERNAL_TOKEN}"))
        .body(axum::body::Body::from(huge.clone()))
        .unwrap();
    assert_eq!(
        relay.router().oneshot(proxied).await.unwrap().status(),
        axum::http::StatusCode::NOT_FOUND
    );
    let authed_huge = axum::http::Request::builder()
        .method(axum::http::Method::POST)
        .uri("/internal/v1/membership-changed")
        .header("authorization", format!("Bearer {INTERNAL_TOKEN}"))
        .body(axum::body::Body::from(huge))
        .unwrap();
    assert_eq!(
        relay.router().oneshot(authed_huge).await.unwrap().status(),
        axum::http::StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        http.get(format!("{base}/internal/v1/shared?a=%FF"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // Authenticated team callers still get 422/400 on invalid inputs and 201 on valid ones.
    let (token, session, _) = enroll(&http, &base, &issuer, "ada", "ada@example.com").await;
    for (method, path) in [
        (Method::POST, "/v1/teams"),
        (Method::PATCH, "/v1/teams/team-0001/members/user-0001"),
        (Method::POST, "/v1/teams/team-0001/machines"),
    ] {
        assert_eq!(
            http.request(method, format!("{base}{path}"))
                .bearer_auth(&token)
                .header(SESSION_HEADER, &session)
                .json(&json!({}))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    assert_eq!(
        http.get(format!("{base}/v1/teams/team-0001/audit?limit=bad"))
            .bearer_auth(&token)
            .header(SESSION_HEADER, &session)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        http.post(format!("{base}/v1/teams"))
            .bearer_auth(&token)
            .header(SESSION_HEADER, &session)
            .json(&json!({"name": "core"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CREATED
    );
}
