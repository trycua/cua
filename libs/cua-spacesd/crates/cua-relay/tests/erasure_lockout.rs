// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! An erased account stays erased: nothing it authenticated with before the
//! erasure, and no request that was let in before it, stores anything of the
//! account again. Device enrollment is off or in its grace period throughout,
//! so nothing but the erasure says no.
// Account erasure is a hosted feature.
#![cfg(feature = "hosted")]

use std::convert::Infallible;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode};
use base64::Engine as _;
use cua_relay::devices::DevicePolicy;
use cua_relay::oidc::testing::FakeIssuer;
use cua_relay::oidc::{OidcConfig, OidcValidator};
use cua_relay::org_access::OrgAccessConfig;
use cua_relay::server::{Relay, RelayConfig};
use http_body_util::BodyExt as _;
use serde_json::{json, Value};
use tower::ServiceExt as _;

const ISSUER: &str = "https://auth.test/realms/cua";
const INTERNAL: &str = "internal-secret";
const ADA: &str = "ada-sub-7f3a";
const BOB: &str = "bob-sub-91c2";
const HOST: &str = "machine-0001";
const BOBS: &str = "machine-0002";
const WAIT: Duration = Duration::from_secs(10);
const ERASED: &str = "the account was erased";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Enrollment {
    Off,
    Grace,
}

struct Env {
    relay: Relay,
    issuer: FakeIssuer,
    dir: tempfile::TempDir,
}

impl Env {
    fn new(enrollment: Enrollment) -> Self {
        let issuer = FakeIssuer::new(ISSUER);
        let dir = tempfile::tempdir().unwrap();
        let hub = Arc::new(cua_push::PushHub::new(
            cua_push::Registry::open(dir.path().join("push.json")).unwrap(),
            Arc::new(cua_push::MockProvider::new()),
        ));
        let relay = Relay::new(RelayConfig {
            oidc: Some(Arc::new(OidcValidator::with_jwks(
                OidcConfig::new(ISSUER),
                issuer.jwks(),
            ))),
            state_file: Some(dir.path().join("state.json")),
            device_enrollment: enrollment == Enrollment::Grace,
            device_policy: DevicePolicy {
                grace_secs: 7 * 86_400,
                ..DevicePolicy::default()
            },
            // Phone support refuses a new computer from a token alone during
            // the grace period: leave it to the relay that has none.
            push: (enrollment == Enrollment::Off)
                .then(|| cua_relay::push_api::PushConfig::new(hub)),
            org_access: OrgAccessConfig {
                internal_token: Some(INTERNAL.into()),
                ..Default::default()
            },
            ..RelayConfig::default()
        });
        Self { relay, issuer, dir }
    }

    fn token(&self, sub: &str) -> String {
        let email = format!("{}@example.test", &sub[..3]);
        self.issuer.token(sub, Some(&email), "cua-relay", 600)
    }

    /// Waits out the second the erasure ended in: a token issued within it
    /// counts as from before.
    async fn new_token(&self, sub: &str) -> String {
        tokio::time::sleep(Duration::from_millis(1100)).await;
        self.token(sub)
    }

    async fn call(&self, method: &str, path: &str, auth: &str, body: Value) -> (StatusCode, Value) {
        let body = match body {
            Value::Null => Body::empty(),
            v => Body::from(v.to_string()),
        };
        answer(
            self.relay
                .router()
                .oneshot(request(method, path, auth, body)),
        )
        .await
    }

    async fn register(&self, sub: &str, id: &str, allow: &[&str]) -> String {
        let body = json!({"id": id, "name": id, "allow": allow});
        let (status, v) = self
            .call("POST", "/v1/machines", &self.token(sub), body)
            .await;
        assert_eq!(status, StatusCode::CREATED, "{v}");
        v["machine_token"].as_str().unwrap().to_owned()
    }

    async fn erase(&self, sub: &str) -> Value {
        let path = format!("/internal/v1/accounts/{sub}");
        let (status, v) = self.call("DELETE", &path, INTERNAL, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["complete"], true, "{v}");
        v
    }

    /// Nothing the relay keeps names `sub`.
    async fn assert_nothing_of(&self, sub: &str, what: &str) {
        self.relay.flush_state().await;
        assert!(self.relay.audit_kinds(sub).is_empty(), "{what}: audit log");
        assert!(
            self.relay.meter().all().iter().all(|r| r.user != sub),
            "{what}: usage"
        );
        assert_no_file_has(self.dir.path(), sub, what);
    }
}

fn assert_no_file_has(dir: &Path, needle: &str, what: &str) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            assert_no_file_has(&path, needle, what);
        } else {
            let raw = std::fs::read(&path).unwrap();
            assert!(
                !String::from_utf8_lossy(&raw).contains(needle),
                "{what}: {} names it",
                path.display()
            );
        }
    }
}

fn request(method: &str, path: &str, auth: &str, body: Body) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {auth}"))
        .header("content-type", "application/json")
        .body(body)
        .unwrap()
}

async fn answer(
    call: impl Future<Output = Result<axum::response::Response, Infallible>>,
) -> (StatusCode, Value) {
    let response = tokio::time::timeout(WAIT, call).await.unwrap().unwrap();
    let status = response.status();
    let raw = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&raw).into_owned();
    (
        status,
        serde_json::from_slice(&raw).unwrap_or(Value::String(text)),
    )
}

/// A call whose handler is let in and then waits for the rest of its body.
struct Stalled {
    call: tokio::task::JoinHandle<(StatusCode, Value)>,
    rest: tokio::sync::mpsc::UnboundedSender<Bytes>,
}

/// Sends `body` but for its last byte, and waits until the handler has asked
/// for that one.
async fn stall(relay: &Relay, method: &str, path: &str, auth: &str, body: Value) -> Stalled {
    let mut body = body.to_string().into_bytes();
    body.pop();
    let mut first = Some(Bytes::from(body));
    let (rest, mut next) = tokio::sync::mpsc::unbounded_channel::<Bytes>();
    let (asked, waits) = tokio::sync::oneshot::channel();
    let mut asked = Some(asked);
    let stream = futures_util::stream::poll_fn(move |cx| {
        if let Some(chunk) = first.take() {
            return std::task::Poll::Ready(Some(Ok::<_, Infallible>(chunk)));
        }
        if let Some(asked) = asked.take() {
            let _ = asked.send(());
        }
        next.poll_recv(cx).map(|chunk| chunk.map(Ok))
    });
    let call = relay
        .router()
        .oneshot(request(method, path, auth, Body::from_stream(stream)));
    let call = tokio::spawn(answer(call));
    tokio::time::timeout(WAIT, waits)
        .await
        .unwrap_or_else(|_| panic!("{method} {path} never read its body"))
        .unwrap_or_else(|_| panic!("{method} {path} was refused before its body"));
    Stalled { call, rest }
}

fn ticket(sub: &str) -> String {
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let expires = (cua_relay::assertion::now_secs() + 600) * 1000;
    let claims = json!({"s": "viewer", "r": "sess", "p": sub, "e": expires, "n": "abc"});
    format!("v1.{}.c2ln", b64.encode(claims.to_string()))
}

/// Every route an account token opens.
fn account_routes(enrollment: Enrollment) -> Vec<(&'static str, &'static str)> {
    let mut routes = vec![
        ("GET", "/v1/machines"),
        ("POST", "/v1/machines"),
        ("GET", "/v1/machines/machine-0002"),
        ("PATCH", "/v1/machines/machine-0002"),
        ("DELETE", "/v1/machines/machine-0002"),
        ("POST", "/v1/machines/machine-0002/stop-sharing"),
        ("POST", "/v1/machines/machine-0002/start-sharing"),
        ("POST", "/v1/machines/machine-0002/confirm"),
        ("POST", "/v1/machines/machine-0002/leave"),
        ("GET", "/v1/pairing-codes"),
        ("POST", "/v1/pairing-codes"),
        ("DELETE", "/v1/pairing-codes/pc_1"),
        ("GET", "/v1/spaces/settings"),
        ("PUT", "/v1/spaces/settings"),
        ("GET", "/v1/spaces/default"),
        ("GET", "/v1/teams"),
        ("POST", "/v1/teams"),
        ("POST", "/v1/teams/join"),
        ("GET", "/v1/teams/team-1"),
        ("PATCH", "/v1/teams/team-1"),
        ("DELETE", "/v1/teams/team-1"),
        ("POST", "/v1/teams/team-1/leave"),
        ("POST", "/v1/teams/team-1/invites"),
        ("POST", "/v1/teams/team-1/machines"),
        ("GET", "/v1/teams/team-1/audit"),
        ("GET", "/v1/usage"),
        ("GET", "/m/machine-0002/probe"),
    ];
    match enrollment {
        Enrollment::Off => routes.extend([
            ("GET", "/v1/push"),
            ("PUT", "/v1/push/registrations/dev_00000001"),
            ("DELETE", "/v1/push/registrations/dev_00000001"),
            ("GET", "/v1/push/preferences"),
            ("PUT", "/v1/push/preferences"),
            ("POST", "/v1/push/events"),
        ]),
        Enrollment::Grace => routes.extend([
            ("GET", "/v1/devices"),
            ("POST", "/v1/devices"),
            ("POST", "/v1/devices/session"),
            ("POST", "/v1/devices/approve"),
            ("POST", "/v1/devices/revoke-phones"),
            ("PATCH", "/v1/devices/dev_00000001"),
            ("DELETE", "/v1/devices/dev_00000001"),
            ("GET", "/v1/audit"),
            ("GET", "/v1/pool"),
            ("POST", "/v1/pool/lease"),
            ("POST", "/v1/pool/log"),
            ("PUT", "/v1/pool/keys"),
        ]),
    }
    routes
}

#[tokio::test]
async fn a_token_from_before_the_erasure_opens_no_route_and_a_new_one_does() {
    for enrollment in [Enrollment::Off, Enrollment::Grace] {
        let env = Env::new(enrollment);
        let old = env.token(ADA);
        env.register(ADA, HOST, &[]).await;
        env.register(BOB, BOBS, &[ADA]).await;
        let (status, _) = env.call("GET", "/v1/machines", &old, Value::Null).await;
        assert_eq!(status, StatusCode::OK);

        assert_eq!(env.erase(ADA).await["machines"], 1);
        let routes = account_routes(enrollment);
        let refused = |when: &'static str| {
            let (env, old, routes) = (&env, &old, &routes);
            async move {
                for (method, path) in routes {
                    let what = format!("{enrollment:?}, {when}: {method} {path}");
                    let body = json!({"id": HOST, "name": "back"});
                    let (status, v) = env.call(method, path, old, body).await;
                    assert_eq!(status, StatusCode::UNAUTHORIZED, "{what}: {v}");
                    assert!(v.to_string().contains(ERASED), "{what}: {v}");
                }
                env.assert_nothing_of(ADA, &format!("{enrollment:?}, {when}"))
                    .await;
            }
        };
        refused("after").await;
        // The erasure itself is not kept out, and stays idempotent.
        assert_eq!(env.erase(ADA).await["machines"], 0);
        // Nor does it need the mark: while one runs the account is out.
        let erasing = env.relay.begin_erase(ADA);
        refused("during").await;
        assert_eq!(env.erase(ADA).await["machines"], 0);
        drop(erasing);

        // Whoever signs up again with the id starts afresh.
        let new = env.new_token(ADA).await;
        let body = json!({"id": HOST, "name": "new"});
        let (status, v) = env.call("POST", "/v1/machines", &new, body).await;
        assert_eq!(status, StatusCode::CREATED, "{enrollment:?}: {v}");
        let machine = v["machine_token"].as_str().unwrap();
        let own = format!("/v1/machines/{HOST}");
        let (status, _) = env.call("GET", &own, machine, Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        let (status, v) = env.call("POST", "/v1/pairing-codes", &new, json!({})).await;
        assert_eq!(status, StatusCode::CREATED, "{v}");
        let code = format!("cpc_{}", v["code"].as_str().unwrap());
        let body = json!({"id": "machine-0003", "name": "paired"});
        let (status, v) = env.call("POST", "/v1/machines", &code, body).await;
        assert_eq!(status, StatusCode::CREATED, "{v}");
        // The new account does not bring the old token back.
        let (status, _) = env.call("GET", "/v1/machines", &old, Value::Null).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // Bob never noticed.
        let (status, v) = env
            .call("GET", "/v1/machines", &env.token(BOB), Value::Null)
            .await;
        assert_eq!(
            (status, v["machines"][0]["id"].as_str()),
            (StatusCode::OK, Some(BOBS))
        );
    }
}

#[tokio::test]
async fn the_accounts_other_credentials_are_refused_while_it_is_erased() {
    let env = Env::new(Enrollment::Grace);
    let ada = env.token(ADA);
    let machine = env.register(ADA, HOST, &[BOB]).await;
    env.register(BOB, BOBS, &[ADA]).await;
    let (_, code) = env.call("POST", "/v1/pairing-codes", &ada, json!({})).await;
    let code = format!("cpc_{}", code["code"].as_str().unwrap());
    let connect = |machine: &str| {
        let mut r = request("GET", cua_relay::CONNECT_PATH, machine, Body::empty());
        for (name, value) in [
            ("connection", "upgrade"),
            ("upgrade", "websocket"),
            ("sec-websocket-version", "13"),
            ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
            (cua_relay::MACHINE_ID_HEADER, HOST),
        ] {
            r.headers_mut().insert(name, value.parse().unwrap());
        }
        r
    };
    let media = format!("/m/{BOBS}/media?ticket={}", ticket(ADA));
    let by_ticket = || async {
        let r = Request::builder().uri(&media).body(Body::empty()).unwrap();
        answer(env.relay.router().oneshot(r)).await.0
    };
    let own = format!("/v1/machines/{HOST}");
    assert_eq!(by_ticket().await, StatusCode::BAD_GATEWAY, "bob is offline");

    let erasing = env.relay.begin_erase(ADA);
    for (method, path, auth, body) in [
        ("GET", own.clone(), &machine, Value::Null),
        ("DELETE", own.clone(), &machine, Value::Null),
        ("POST", format!("{own}/stop-sharing"), &machine, Value::Null),
        (
            "POST",
            format!("{own}/pending-deletions/space-0001/ack"),
            &machine,
            Value::Null,
        ),
        (
            "POST",
            "/v1/machines".to_owned(),
            &code,
            json!({"id": "machine-0003"}),
        ),
    ] {
        let (status, v) = env.call(method, &path, auth, body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}: {v}");
    }
    let serve = hyper_util::service::TowerToHyperService::new(env.relay.router());
    let (ours, theirs) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(hyper_util::rt::TokioIo::new(theirs), serve)
            .with_upgrades()
            .await;
    });
    let (mut http, connection) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(ours))
            .await
            .unwrap();
    tokio::spawn(connection.with_upgrades());
    let joined = http.send_request(connect(&machine)).await.unwrap();
    assert_eq!(joined.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(by_ticket().await, StatusCode::FORBIDDEN);
    // Others cannot use its computer, but are not signed out for it.
    let bob = env.token(BOB);
    let (status, _) = env.call("GET", &own, &bob, Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let probe = format!("/m/{HOST}/probe");
    let (status, _) = env.call("GET", &probe, &bob, Value::Null).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    // An erasure that gave up lets go of the account.
    drop(erasing);
    let (status, _) = env.call("GET", &own, &machine, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
}

/// A `GET` that may carry an account token.
async fn get(env: &Env, path: &str, auth: Option<&str>) -> (StatusCode, Value) {
    let mut r = Request::builder().uri(path);
    if let Some(auth) = auth {
        r = r.header("authorization", format!("Bearer {auth}"));
    }
    let r = r.body(Body::empty()).unwrap();
    answer(env.relay.router().oneshot(r)).await
}

#[tokio::test]
async fn a_ticket_does_not_stand_in_for_the_token_of_an_erased_account() {
    for enrollment in [Enrollment::Off, Enrollment::Grace] {
        let env = Env::new(enrollment);
        let old = env.token(ADA);
        env.register(BOB, BOBS, &[]).await;
        env.erase(ADA).await;
        let media = format!("/m/{BOBS}/media?ticket={}", ticket(BOB));
        let (status, v) = get(&env, &media, Some(&old)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{enrollment:?}: {v}");
        assert!(v.to_string().contains(ERASED), "{enrollment:?}: {v}");
        // Other tokens that do not verify still leave it to the ticket.
        let (status, _) = get(&env, &media, Some("not-a-token")).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{enrollment:?}");
    }
}

#[tokio::test]
async fn a_computer_whose_owner_is_erased_answers_like_an_unknown_one() {
    let env = Env::new(Enrollment::Off);
    env.register(ADA, HOST, &[BOB]).await;
    let bob = env.token(BOB);
    let _erasing = env.relay.begin_erase(ADA);
    for (path, auth, expected) in [
        ("probe".to_owned(), None, StatusCode::UNAUTHORIZED),
        ("probe".to_owned(), Some(&bob), StatusCode::FORBIDDEN),
        (
            format!("media?ticket={}", ticket(BOB)),
            None,
            StatusCode::BAD_GATEWAY,
        ),
        ("media?sig=abc".to_owned(), None, StatusCode::BAD_GATEWAY),
    ] {
        let auth = auth.map(String::as_str);
        let ask = |id: &'static str| {
            let (env, url) = (&env, format!("/m/{id}/{path}"));
            async move { get(env, &url, auth).await }
        };
        let (status, v) = ask(HOST).await;
        assert_eq!(status, expected, "{path}: {v}");
        let (unknown, u) = ask("machine-9999").await;
        let v = v.to_string().replace(HOST, "machine-9999");
        assert_eq!((status, v), (unknown, u.to_string()), "{path}");
    }
}

#[tokio::test]
async fn a_public_share_stops_when_its_owners_erasure_begins() {
    let env = Env::new(Enrollment::Grace);
    env.register(ADA, HOST, &[]).await;
    let share = format!("/m/{HOST}/share/pub/{}/x", "ab".repeat(20));
    let (status, v) = get(&env, &share, None).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "ada is offline: {v}");
    let _erasing = env.relay.begin_erase(ADA);
    let (status, v) = get(&env, &share, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_let_in_before_the_erasure_writes_nothing_after_it() {
    for enrollment in [Enrollment::Off, Enrollment::Grace] {
        let env = Env::new(enrollment);
        let ada = env.token(ADA);
        let bob = env.token(BOB);
        env.register(ADA, HOST, &[]).await;
        env.register(BOB, BOBS, &[ADA]).await;
        let (_, code) = env.call("POST", "/v1/pairing-codes", &ada, json!({})).await;
        let code = format!("cpc_{}", code["code"].as_str().unwrap());

        let mut calls = vec![
            ("POST", "/v1/machines", &ada, json!({"id": "machine-0003"})),
            ("POST", "/v1/machines", &code, json!({"id": "machine-0004"})),
            ("POST", "/v1/pairing-codes", &ada, json!({"name": "late"})),
            (
                "PATCH",
                "/v1/machines/machine-0001",
                &ada,
                json!({"name": "late"}),
            ),
            (
                "PUT",
                "/v1/spaces/settings",
                &ada,
                json!({"default_space": format!("relay:{HOST}")}),
            ),
        ];
        if enrollment == Enrollment::Off {
            calls.push((
                "PUT",
                "/v1/push/registrations/dev_00000001",
                &ada,
                json!({"platform": "ios", "token": "ab".repeat(32), "app_id": "ai.cua.spaces.mobile"}),
            ));
        }
        let mut stalled = Vec::new();
        for (method, path, auth, body) in calls {
            let call = stall(&env.relay, method, path, auth, body).await;
            stalled.push((format!("{enrollment:?}: {method} {path}"), call));
        }
        let bobs = stall(
            &env.relay,
            "POST",
            "/v1/machines",
            &bob,
            json!({"id": "machine-0005"}),
        )
        .await;

        // None of them holds the erasure up, however long its client takes.
        assert_eq!(env.erase(ADA).await["machines"], 1);
        for (what, call) in stalled {
            // The rest of the body comes too late.
            let _ = call.rest.send(Bytes::from_static(b"}"));
            let (status, v) = call.call.await.unwrap();
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{what}: {v}");
            assert_eq!(v["error"], ERASED, "{what}: {v}");
            assert_eq!(v["code"], "unauthenticated", "{what}: {v}");
        }
        env.assert_nothing_of(ADA, &format!("{enrollment:?}")).await;

        // Somebody else's request goes on.
        bobs.rest.send(Bytes::from_static(b"}")).unwrap();
        drop(bobs.rest);
        let (status, v) = bobs.call.await.unwrap();
        assert_eq!(status, StatusCode::CREATED, "{v}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_racing_the_erasure_leave_nothing_behind() {
    let env = Env::new(Enrollment::Off);
    for round in 0..20 {
        let sub = format!("racer-{round}-sub");
        let token = env.token(&sub);
        let mut racers = tokio::task::JoinSet::new();
        for n in 0..8 {
            let (router, token) = (env.relay.router(), token.clone());
            racers.spawn(async move {
                let (path, body) = match n % 2 {
                    0 => (
                        "/v1/machines",
                        json!({"id": format!("machine-{round:02}{n:02}")}),
                    ),
                    _ => ("/v1/pairing-codes", json!({})),
                };
                let body = Body::from(body.to_string());
                answer(router.oneshot(request("POST", path, &token, body)))
                    .await
                    .0
            });
        }
        tokio::time::sleep(Duration::from_micros(200 * round)).await;
        env.erase(&sub).await;
        while let Some(status) = racers.join_next().await {
            let status = status.unwrap();
            assert!(
                status == StatusCode::CREATED || status == StatusCode::UNAUTHORIZED,
                "{status}"
            );
        }
        env.assert_nothing_of(&sub, &format!("round {round}")).await;
    }
}
