// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A connected chat (ChatGPT, Claude.ai) makes one call, on a Cua Live computer
//! its account owns, and lists those computers. Nobody else makes that call.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use cua_push::{MockProvider, PushHub, Registry};
use cua_relay::assertion::TrustedKeys;
use cua_relay::connector::{CONNECTOR_CALL_PATH, CONNECTOR_PARTY};
use cua_relay::devices::{register_message, session_message, DevicePolicy};
use cua_relay::oidc::testing::FakeIssuer;
use cua_relay::oidc::{OidcConfig, OidcValidator};
use cua_relay::push_api::PushConfig;
use cua_relay::server::{Relay, RelayConfig};
use reqwest::{Method, StatusCode};
use ring::signature::KeyPair as _;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const ISSUER: &str = "https://auth.test/realms/cua";
const STATIC_TOKEN: &str = "static-relay-token";
const BODY: &str = r#"{"method":"run_task","args":{"goal":"open the calendar"}}"#;

fn b64() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
}

struct Device {
    pair: ring::signature::EcdsaKeyPair,
    id: String,
    /// `cua-spaces-mobile` for a phone, `cua-cli` for a computer.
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

async fn start(parties: &[&str], phone_support: bool) -> Env {
    let issuer = FakeIssuer::new(ISSUER);
    let hub = Arc::new(PushHub::new(
        Registry::in_memory(),
        Arc::new(MockProvider::new()),
    ));
    let mut oidc = OidcConfig::new(ISSUER);
    oidc.authorized_parties = parties.iter().map(|p| p.to_string()).collect();
    let relay = Relay::new(RelayConfig {
        tokens: vec![STATIC_TOKEN.into()],
        admin_token: Some("admin".into()),
        oidc: Some(Arc::new(OidcValidator::with_jwks(oidc, issuer.jwks()))),
        device_policy: DevicePolicy {
            grace_secs: 0,
            ..DevicePolicy::default()
        },
        push: phone_support.then(|| PushConfig::new(hub)),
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

async fn start_on() -> Env {
    start(&["cua-cli", "cua-spaces-mobile", CONNECTOR_PARTY], true).await
}

impl Env {
    fn token(&self, user: &str, client: &str) -> String {
        self.issuer
            .token_for_client(user, None, "cua-relay", 600, client)
    }

    /// The gateway's token for `user`, for `chat`.
    fn gateway(&self, user: &str, chat: impl Into<Value>) -> String {
        self.issuer.set_client(user, chat.into());
        self.token(user, CONNECTOR_PARTY)
    }

    async fn enroll(&self, user: &str, d: &Device) -> String {
        let ts = cua_relay::assertion::now_secs();
        self.issuer.set_auth_time(user, ts as i64);
        let post = |path: &str, body: Value| {
            self.http
                .post(format!("{}{path}", self.base))
                .bearer_auth(self.token(user, d.client))
                .json(&body)
                .send()
        };
        let r = post(
            "/v1/devices",
            json!({
                "public_key": b64().encode(d.pair.public_key().as_ref()),
                "name": "device", "platform": d.platform, "ts": ts,
                "sig": d.sign(&register_message(&d.id, ts)), "bootstrap": true,
            }),
        )
        .await
        .unwrap();
        assert!(r.status().is_success(), "register: {}", r.status());
        let r = post(
            "/v1/devices/session",
            json!({"device_id": d.id, "ts": ts, "sig": d.sign(&session_message(&d.id, ts))}),
        )
        .await
        .unwrap();
        let v: Value = r.json().await.unwrap();
        v["session"].as_str().unwrap().to_owned()
    }

    /// Connects a computer that answers every call with what it was sent.
    /// `reached` counts the calls that arrived.
    async fn join(&self, id: &str, token: &str) -> Arc<AtomicUsize> {
        let reached = Arc::new(AtomicUsize::new(0));
        let count = reached.clone();
        let app = axum::Router::new().fallback(axum::routing::any(
            move |uri: axum::http::Uri, h: axum::http::HeaderMap, body: String| {
                count.fetch_add(1, Ordering::SeqCst);
                let header = |name: &str| h.get(name).map(|v| v.to_str().unwrap().to_owned());
                let seen = json!({
                    "path": uri.to_string(),
                    "body": body,
                    "assertion": header("x-cua-relay-assertion"),
                    "authorization": header("authorization"),
                    "relay_authorization": header("x-cua-relay-authorization"),
                    "device_session": header("x-cua-device-session"),
                });
                async move { axum::Json(seen) }
            },
        ));
        let local = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = local.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(local, app).await;
        });
        let mut join = cua_relay::client::JoinConfig::new(
            self.base.replace("http://", "ws://"),
            token.to_owned(),
            id.to_owned(),
            addr,
        );
        join.heartbeat = Duration::from_secs(2);
        tokio::spawn(cua_relay::client::run(join, self.stop.clone()));
        for _ in 0..200 {
            if self.relay.machine_ids().iter().any(|m| m == id) {
                return reached;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("the computer did not join");
    }

    /// A Cua Live computer of `owner`, shared with `allow`.
    async fn machine(&self, owner: &str, allow: &[&str]) -> (String, Arc<AtomicUsize>) {
        self.machine_with(
            owner,
            allow,
            json!({"cua.live": "1", "cua.host.os": "macos"}),
        )
        .await
    }

    async fn machine_with(
        &self,
        owner: &str,
        allow: &[&str],
        meta: Value,
    ) -> (String, Arc<AtomicUsize>) {
        let computer = Device::new("cua-cli", "macos");
        let session = self.enroll(owner, &computer).await;
        let id = format!("space-{}", &uuid::Uuid::new_v4().simple().to_string()[..16]);
        let reg: Value = self
            .http
            .post(format!("{}/v1/machines", self.base))
            .bearer_auth(self.token(owner, computer.client))
            .header("x-cua-device-session", session)
            .json(&json!({"id": id, "name": "studio", "allow": allow, "meta": meta}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let reached = self.join(&id, reg["machine_token"].as_str().unwrap()).await;
        (id, reached)
    }

    async fn call(&self, id: &str, token: &str) -> (StatusCode, Value) {
        self.send(
            self.http
                .post(format!("{}/m/{id}{CONNECTOR_CALL_PATH}", self.base))
                .bearer_auth(token),
        )
        .await
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> (StatusCode, Value) {
        let r = request
            .header("content-type", "application/json")
            .body(BODY)
            .send()
            .await
            .unwrap();
        let status = r.status();
        let text = r.text().await.unwrap();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }
}

#[tokio::test]
async fn a_chat_reaches_its_owners_computer_with_an_assertion_that_names_it() {
    let env = start_on().await;
    let (id, reached) = env.machine("ada", &[]).await;
    let keys = TrustedKeys::default();
    keys.set_jwks_json(&env.relay.signing_key().jwks().to_string())
        .unwrap();
    for chat in ["chatgpt", "claude"] {
        let token = env.gateway("ada", chat);
        let (status, seen) = env
            .send(
                env.http
                    .post(format!("{}/m/{id}{CONNECTOR_CALL_PATH}", env.base))
                    .bearer_auth(&token)
                    .header("x-cua-relay-assertion", "forged")
                    .header("x-cua-device-session", "forged"),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{seen}");
        assert_eq!(seen["path"], "/cua.live.v1.LiveConnector/Call");
        assert_eq!(seen["body"], BODY);
        // The gateway's token stays at the relay.
        for credential in ["authorization", "relay_authorization", "device_session"] {
            assert_eq!(seen[credential], Value::Null, "{credential}");
        }
        let assertion = seen["assertion"].as_str().unwrap();
        keys.verify(assertion, &id).unwrap();
        let mut parts = assertion.split('.').map(|p| b64().decode(p));
        let header: Value = serde_json::from_slice(&parts.next().unwrap().unwrap()).unwrap();
        assert_eq!(header["alg"], "EdDSA");
        assert_eq!(header["typ"], "JWT");
        let mut claims: Value = serde_json::from_slice(&parts.next().unwrap().unwrap()).unwrap();
        let iat = claims["iat"].as_u64().unwrap();
        assert_eq!(claims["exp"].as_u64().unwrap() - iat, 60);
        assert!(!claims["jti"].as_str().unwrap().is_empty());
        let rest = claims.as_object_mut().unwrap();
        for varies in ["iat", "exp", "jti", "iss"] {
            rest.remove(varies).unwrap();
        }
        // The whole of it: what Cua Live's helper checks, and nothing more.
        assert_eq!(
            claims,
            json!({
                "aud": id, "mid": id, "sub": "ada", "acct": "ada", "name": "User ada",
                "role": "owner", "scope": "env", "dcls": "connector", "client": chat,
            })
        );
    }
    assert_eq!(reached.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_chat_gets_403_on_everything_else() {
    let env = start_on().await;
    let (id, reached) = env.machine("ada", &[]).await;
    let token = env.gateway("ada", "claude");
    let m = |path: &str| format!("/m/{id}{path}");
    let call = m(CONNECTOR_CALL_PATH);
    for (method, path) in [
        // The right path, asked for in another way.
        (Method::GET, call.clone()),
        (Method::PUT, call.clone()),
        (Method::DELETE, call.clone()),
        (Method::POST, format!("{call}/")),
        (Method::POST, format!("{call}?ticket=v1.a.b")),
        (Method::POST, m("/cua.live.v1.LiveConnector/Other")),
        // A phone's calls, and its WebSocket.
        (Method::POST, m("/cua.live.v1.LiveCompanion/CreateTicket")),
        (Method::POST, m("/cua.live.v1.LiveCompanion/Status")),
        (Method::POST, m("/cua.live.v1.LiveCompanion/EmergencyStop")),
        (Method::GET, m("/live/ws")),
        (
            Method::POST,
            m("/cua.env.v1.HostThreadService/CallThreadTool"),
        ),
        (Method::POST, m("/cua.env.v1.SystemService/Health")),
        (Method::POST, m("/cua.env.v1.ProcessService/Run")),
        (Method::GET, m("/files?path=/etc/passwd")),
        (Method::GET, m("/health")),
        (Method::GET, m("/viewer")),
        (Method::GET, m("/share/pub/abc/")),
        (Method::GET, m("")),
        // The relay's own API, its admin routes and tunnels.
        (Method::HEAD, "/v1/machines".into()),
        (Method::POST, "/v1/machines".into()),
        (Method::GET, "/v1/machines/".into()),
        (Method::GET, "/v1/machines?all=1".into()),
        (Method::GET, format!("/v1/machines/{id}")),
        (Method::PATCH, format!("/v1/machines/{id}")),
        (Method::POST, format!("/v1/machines/{id}/stop-sharing")),
        (Method::GET, "/v1/info".into()),
        (Method::GET, "/v1/usage".into()),
        (Method::GET, "/v1/devices".into()),
        (Method::POST, "/v1/devices".into()),
        (Method::POST, "/v1/devices/session".into()),
        (Method::GET, "/v1/audit".into()),
        (Method::GET, "/v1/push".into()),
        (Method::GET, "/v1/pool".into()),
        (Method::POST, "/v1/pairing-codes".into()),
        (Method::DELETE, format!("/v1/machines/{id}")),
        (Method::GET, "/metrics".into()),
        (Method::GET, "/readyz".into()),
        (Method::GET, "/relay/v1/machines".into()),
        (Method::GET, "/relay/v1/mesh".into()),
        (Method::GET, cua_relay::CONNECT_PATH.into()),
        (Method::GET, cua_mesh::proto::CONNECT_PATH.into()),
        (Method::GET, "/nowhere".into()),
    ] {
        for header in ["authorization", "x-cua-relay-authorization"] {
            let (status, said) = env
                .send(
                    env.http
                        .request(method.clone(), format!("{}{path}", env.base))
                        .header(header, format!("Bearer {token}")),
                )
                .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {said}");
        }
    }
    // An upgrade of the right path is a WebSocket, whatever its method.
    let (status, _) = env
        .send(
            env.http
                .post(format!("{}{call}", env.base))
                .bearer_auth(&token)
                .header("connection", "upgrade")
                .header("upgrade", "websocket"),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(reached.load(Ordering::SeqCst), 0);
    assert_eq!(env.call(&id, &token).await.0, StatusCode::OK);
}

#[tokio::test]
async fn a_chat_lists_its_owners_cua_live_computers_and_only_the_safe_fields() {
    let env = start_on().await;
    let (mine, _) = env.machine("ada", &["carol@example.com"]).await;
    // Not listed: a Space, a computer with the mark off, and Bob's, shared with Ada.
    env.machine_with("ada", &[], json!({"cua.host.os": "linux"}))
        .await;
    env.machine_with("ada", &[], json!({"cua.live": "0"})).await;
    let (bobs, _) = env.machine("bob", &["ada"]).await;
    let list = |token: String| {
        env.send(
            env.http
                .get(format!("{}/v1/machines", env.base))
                .bearer_auth(token),
        )
    };
    let record = |id: &str| {
        json!({"machines": [{
            "id": id, "name": "studio", "role": "owner", "online": true,
            "sharing": true, "confirmed": true, "meta": {"cua.live": "1"},
        }]})
    };
    for chat in ["chatgpt", "claude"] {
        let (status, seen) = list(env.gateway("ada", chat)).await;
        assert_eq!((status, seen), (StatusCode::OK, record(&mine)));
    }
    let (status, seen) = list(env.gateway("bob", "claude")).await;
    assert_eq!((status, seen), (StatusCode::OK, record(&bobs)));
    let (status, seen) = list(env.gateway("carol", "claude")).await;
    assert_eq!((status, seen), (StatusCode::OK, json!({"machines": []})));
    for chat in [Value::Null, json!("gemini")] {
        assert_eq!(
            list(env.gateway("ada", chat)).await.0,
            StatusCode::FORBIDDEN
        );
    }
    env.issuer.set_client("ada", "claude".into());
    let expired = env
        .issuer
        .token_for_client("ada", None, "cua-relay", -120, CONNECTOR_PARTY);
    assert_eq!(list(expired).await.0, StatusCode::UNAUTHORIZED);
    // An account's own list is as it was.
    let device = Device::new("cua-cli", "macos");
    let session = env.enroll("ada", &device).await;
    let (_, seen) = env
        .send(
            env.http
                .get(format!("{}/v1/machines", env.base))
                .bearer_auth(env.token("ada", "cua-cli"))
                .header("x-cua-device-session", session),
        )
        .await;
    assert_eq!(seen["machines"].as_array().unwrap().len(), 4);
    assert!(seen["machines"][0]["url"].is_string());
}

#[tokio::test]
async fn no_other_caller_reaches_the_connectors_call() {
    for phone_support in [true, false] {
        let env = start(
            &["cua-cli", "cua-spaces-mobile", CONNECTOR_PARTY],
            phone_support,
        )
        .await;
        let (id, reached) = env.machine("ada", &[]).await;
        // It says it is for a chat: only the gateway's token may.
        env.issuer.set_client("ada", "claude".into());
        let mut callers = vec![(String::new(), String::new())];
        for (client, platform) in [("cua-spaces-mobile", "ios"), ("cua-cli", "macos")] {
            let device = Device::new(client, platform);
            let session = env.enroll("ada", &device).await;
            callers.push((env.token("ada", client), session));
        }
        for (token, session) in &callers {
            for path in [
                CONNECTOR_CALL_PATH.to_owned(),
                format!("{CONNECTOR_CALL_PATH}/"),
                format!("{CONNECTOR_CALL_PATH}?ticket=v1.a.b"),
                format!("{CONNECTOR_CALL_PATH}?sig=abc"),
                "/cua.live.v1.LiveConnector/Other".to_owned(),
            ] {
                let mut request = env
                    .http
                    .post(format!("{}/m/{id}{path}", env.base))
                    .header("x-cua-relay-assertion", "forged");
                if !token.is_empty() {
                    request = request
                        .bearer_auth(token)
                        .header("x-cua-device-session", session);
                }
                let (status, said) = env.send(request).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {said}");
            }
        }
        // An account's token in front of the gateway's does not borrow its call.
        let (status, _) = env
            .send(
                env.http
                    .post(format!("{}/m/{id}{CONNECTOR_CALL_PATH}", env.base))
                    .header(
                        "x-cua-relay-authorization",
                        format!("Bearer {}", env.token("ada", "cua-cli")),
                    )
                    .bearer_auth(env.gateway("ada", "claude")),
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(reached.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn a_chat_reaches_only_a_computer_its_account_owns() {
    for phone_support in [true, false] {
        let env = start(&["cua-cli", CONNECTOR_PARTY], phone_support).await;
        // Bob may use Ada's computer. His chats may not.
        let (id, reached) = env.machine("ada", &["bob"]).await;
        let fixed = env.join("static-box", STATIC_TOKEN).await;
        // Ada's own, but not one that runs Cua Live.
        let (space, space_reached) = env.machine_with("ada", &[], json!({})).await;
        let bob = env.gateway("bob", "chatgpt");
        let (shared, said) = env.call(&id, &bob).await;
        assert_eq!(shared, StatusCode::FORBIDDEN);
        // The same answer for a computer that does not exist.
        assert_eq!(env.call("nobodys", &bob).await, (shared, said));
        // A computer no account owns.
        let ada = env.gateway("ada", "chatgpt");
        assert_eq!(env.call("static-box", &ada).await.0, StatusCode::FORBIDDEN);
        assert_eq!(fixed.load(Ordering::SeqCst), 0);
        assert_eq!(env.call(&space, &ada).await.0, StatusCode::FORBIDDEN);
        assert_eq!(space_reached.load(Ordering::SeqCst), 0);
        assert_eq!(reached.load(Ordering::SeqCst), 0);
        assert_eq!(env.call(&id, &ada).await.0, StatusCode::OK);
    }
}

#[tokio::test]
async fn only_a_known_chat_and_a_good_token_get_through() {
    let env = start_on().await;
    let (id, reached) = env.machine("ada", &[]).await;
    for chat in [
        Value::Null,
        json!(""),
        json!("ChatGPT"),
        json!("gemini"),
        json!(["claude"]),
    ] {
        let token = env.gateway("ada", chat.clone());
        assert_eq!(
            env.call(&id, &token).await.0,
            StatusCode::FORBIDDEN,
            "{chat}"
        );
    }
    // The chat comes from the token, never from a header.
    let (status, _) = env
        .send(
            env.http
                .post(format!("{}/m/{id}{CONNECTOR_CALL_PATH}", env.base))
                .bearer_auth(env.gateway("ada", Value::Null))
                .header("cua_live_client", "claude")
                .header("x-cua-live-client", "claude"),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    env.issuer.set_client("ada", "claude".into());
    let stranger = FakeIssuer::new(ISSUER);
    stranger.set_client("ada", "claude".into());
    for bad in [
        env.issuer
            .token_for_client("ada", None, "cua-relay", -120, CONNECTOR_PARTY),
        // What the chat itself holds is for the gateway, not the relay.
        env.issuer
            .token_for_client("ada", None, "cua-live-mcp", 600, CONNECTOR_PARTY),
        stranger.token_for_client("ada", None, "cua-relay", 600, CONNECTOR_PARTY),
    ] {
        assert_eq!(env.call(&id, &bad).await.0, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(reached.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn it_is_off_until_the_gateway_is_listed_by_name() {
    for parties in [&[][..], &["cua-cli"][..]] {
        let env = start(parties, true).await;
        let (id, reached) = env.machine("ada", &[]).await;
        let token = env.gateway("ada", "claude");
        assert_eq!(env.call(&id, &token).await.0, StatusCode::FORBIDDEN);
        let (status, _) = env
            .send(
                env.http
                    .get(format!("{}/v1/machines", env.base))
                    .bearer_auth(&token),
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(reached.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn a_computer_that_stopped_sharing_is_closed_to_chats() {
    let env = start_on().await;
    let (id, reached) = env.machine("ada", &[]).await;
    let computer = Device::new("cua-cli", "macos");
    let session = env.enroll("ada", &computer).await;
    let r = env
        .http
        .post(format!("{}/v1/machines/{id}/stop-sharing", env.base))
        .bearer_auth(env.token("ada", "cua-cli"))
        .header("x-cua-device-session", session)
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.status());
    let token = env.gateway("ada", "claude");
    assert_eq!(env.call(&id, &token).await.0, StatusCode::FORBIDDEN);
    assert_eq!(reached.load(Ordering::SeqCst), 0);
}

async fn raw_post(base: &str, target: &str, headers: &[(&str, &str)]) -> (u16, String) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let addr = base.strip_prefix("http://").unwrap();
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut raw = format!(
        "POST {target} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        BODY.len()
    );
    for (name, value) in headers {
        raw.push_str(name);
        raw.push_str(": ");
        raw.push_str(value);
        raw.push_str("\r\n");
    }
    raw.push_str("\r\n");
    raw.push_str(BODY);
    stream.write_all(raw.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    let text = String::from_utf8_lossy(&response).into_owned();
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("bad status line for {target}: {text:?}"));
    (status, text)
}

#[tokio::test]
async fn encoded_or_share_traversed_paths_never_reach_the_connector() {
    let env = start_on().await;
    let (id, reached) = env.machine("ada", &[]).await;
    let computer = Device::new("cua-cli", "macos");
    let session = env.enroll("ada", &computer).await;
    let owner_auth = format!("Bearer {}", env.token("ada", "cua-cli"));
    let owner = [
        ("authorization", owner_auth.as_str()),
        ("x-cua-device-session", session.as_str()),
    ];
    let chat_auth = format!("Bearer {}", env.gateway("ada", "claude"));
    let chat = [("authorization", chat_auth.as_str())];
    let pub_tok = "ab".repeat(20);
    let priv_sid = "cd".repeat(8);

    // Owner token and anonymous callers cannot bypass with slashes, encoding, or dots.
    for tail in [
        "//cua.live.v1.LiveConnector/Call",
        "/%63ua.live.v1.LiveConnector/Call",
        "/%2563ua.live.v1.LiveConnector/Call",
        "/%2fcua.live.v1.LiveConnector/Call",
        "/a/../cua.live.v1.LiveConnector/Call",
    ] {
        let target = format!("/m/{id}{tail}");
        for headers in [&[][..], &owner[..], &chat[..]] {
            let (status, text) = raw_post(&env.base, &target, headers).await;
            assert_eq!(status, 403, "{target}: {text}");
        }
    }

    // Neither public nor private share links reach the connector path.
    for target in [
        format!("/m/{id}/share/pub/{pub_tok}/../../../cua.live.v1.LiveConnector/Call"),
        format!("/m/{id}/share/pub/{pub_tok}/..%2f..%2f..%2fcua.live.v1.LiveConnector/Call"),
        format!("/m/{id}/share/pub/{pub_tok}/../../../%63ua.live.v1.LiveConnector/Call"),
        format!("/m/{id}/share/{priv_sid}/../../cua.live.v1.LiveConnector/Call"),
    ] {
        for headers in [&[][..], &owner[..], &chat[..]] {
            let (status, text) = raw_post(&env.base, &target, headers).await;
            assert_eq!(status, 403, "{target}: {text}");
        }
    }
    assert_eq!(reached.load(Ordering::SeqCst), 0);

    // Normal public share traffic still goes through.
    let (status, text) = raw_post(&env.base, &format!("/m/{id}/share/pub/{pub_tok}/ok"), &[]).await;
    assert_eq!(status, 200, "{text}");
    assert_eq!(reached.load(Ordering::SeqCst), 1);
}
