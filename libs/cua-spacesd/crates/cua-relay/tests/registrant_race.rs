// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A machine join is checked before its WebSocket upgrade and settled after
//! it. These tests hold a join between the two while the id changes hands:
//! the late join is refused and the session already in keeps running.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http;
use cua_relay::oidc::testing::FakeIssuer;
use cua_relay::oidc::{OidcConfig, OidcValidator};
use cua_relay::server::{Relay, RelayConfig};
use cua_relay::{CONNECT_PATH, MACHINE_ID_HEADER, VERSION_HEADER};
use futures_util::StreamExt as _;
use serde_json::{json, Value};
use tokio::io::DuplexStream;
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use tower::ServiceExt as _;

const ISSUER: &str = "https://auth.test/realms/cua";
const FIRST: &str = "first-static-token";
const SECOND: &str = "second-static-token";
const ID: &str = "machine-0001";
const WAIT: Duration = Duration::from_secs(10);

fn relay_with(issuer: &FakeIssuer, max_machines_per_token: usize) -> Relay {
    Relay::new(RelayConfig {
        tokens: vec![FIRST.into(), SECOND.into()],
        max_machines_per_token,
        oidc: Some(Arc::new(OidcValidator::with_jwks(
            OidcConfig::new(ISSUER),
            issuer.jwks(),
        ))),
        device_enrollment: false,
        ..RelayConfig::default()
    })
}

type Socket = WebSocketStream<DuplexStream>;

/// A join the relay has answered with 101 and not yet settled: hyper hands
/// the connection over only once it has the response, which is held here.
struct HeldJoin {
    release: oneshot::Sender<()>,
    client: tokio::task::JoinHandle<Socket>,
}

impl HeldJoin {
    /// Lets the upgrade complete.
    async fn release(self) -> Socket {
        self.release.send(()).unwrap();
        tokio::time::timeout(WAIT, self.client)
            .await
            .expect("the upgrade completes")
            .unwrap()
    }
}

/// Starts joining `id` with `token`. `version` names the session in
/// [`Relay::status`].
async fn hold_join(relay: &Relay, id: &str, token: &str, version: &str) -> HeldJoin {
    let (ours, theirs) = tokio::io::duplex(64 * 1024);
    let (answered_tx, answered) = oneshot::channel();
    let (release, released) = oneshot::channel::<()>();
    let once = Arc::new(Mutex::new(Some((answered_tx, released))));
    let router = relay.router();
    let service =
        hyper::service::service_fn(move |request: http::Request<hyper::body::Incoming>| {
            let router = router.clone();
            let (answered, released) = once.lock().unwrap().take().expect("one request");
            async move {
                let response = router.oneshot(request.map(axum::body::Body::new)).await;
                let _ = answered.send(response.as_ref().unwrap().status());
                let _ = released.await;
                response
            }
        });
    tokio::spawn(async move {
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(hyper_util::rt::TokioIo::new(theirs), service)
            .with_upgrades()
            .await;
    });
    let mut request = format!("ws://relay.test{CONNECT_PATH}")
        .into_client_request()
        .unwrap();
    let headers = request.headers_mut();
    headers.insert(
        http::header::AUTHORIZATION,
        format!("Bearer {token}").parse().unwrap(),
    );
    headers.insert(MACHINE_ID_HEADER, id.parse().unwrap());
    headers.insert(VERSION_HEADER, version.parse().unwrap());
    let client = tokio::spawn(async move {
        tokio_tungstenite::client_async(request, ours)
            .await
            .unwrap()
            .0
    });
    let status = tokio::time::timeout(WAIT, answered).await.unwrap().unwrap();
    assert_eq!(status, http::StatusCode::SWITCHING_PROTOCOLS, "{version}");
    HeldJoin { release, client }
}

/// The versions of the sessions connected as `id`.
fn sessions(relay: &Relay, id: &str) -> Vec<String> {
    relay
        .status()
        .into_iter()
        .filter(|m| m.id == id)
        .map(|m| m.version)
        .collect()
}

async fn wait_online(relay: &Relay, id: &str, version: &str) {
    tokio::time::timeout(WAIT, async {
        while sessions(relay, id) != [version] {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{version} is not online: {:?}", sessions(relay, id)));
}

/// Reads `socket` until the relay ends it, past the tunnel's own frames.
async fn ended(socket: &mut Socket) -> Option<Message> {
    loop {
        match socket.next().await {
            Some(Ok(Message::Binary(_))) => {}
            Some(Ok(message)) => return Some(message),
            Some(Err(_)) | None => return None,
        }
    }
}

/// The relay closes `socket` with this code and reason.
async fn assert_refused(mut socket: Socket, code: CloseCode, reason: &str) {
    match tokio::time::timeout(WAIT, ended(&mut socket)).await {
        Ok(Some(Message::Close(Some(frame)))) => {
            assert_eq!((frame.code, frame.reason.as_ref()), (code, reason));
        }
        other => panic!("not refused: {other:?}"),
    }
}

/// `socket` is still the session of `id`, and open.
async fn assert_untouched(relay: &Relay, id: &str, version: &str, socket: &mut Socket) {
    assert_eq!(sessions(relay, id), [version]);
    let end = tokio::time::timeout(Duration::from_millis(200), ended(socket)).await;
    assert!(end.is_err(), "the session ended: {end:?}");
    assert_eq!(sessions(relay, id), [version]);
}

async fn api(relay: &Relay, method: &str, path: &str, account: &str, body: Value) -> Value {
    let request = http::Request::builder()
        .method(method)
        .uri(path)
        .header(http::header::AUTHORIZATION, format!("Bearer {account}"))
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    let response = relay.router().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    assert!(
        status.is_success(),
        "{method} {path}: {status} {}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

/// Registers `id` for `account`; returns its machine token.
async fn register(relay: &Relay, account: &str, id: &str) -> String {
    let body = json!({"id": id, "name": id});
    api(relay, "POST", "/v1/machines", account, body).await["machine_token"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn ada(issuer: &FakeIssuer) -> String {
    issuer.token("ada-sub", Some("ada@example.com"), "cua-relay", 300)
}

#[tokio::test]
async fn a_second_static_token_cannot_evict_the_first_to_join() {
    let issuer = FakeIssuer::new(ISSUER);
    // Either order of arrival: whoever settles first keeps the id.
    for (winner, loser) in [(FIRST, SECOND), (SECOND, FIRST)] {
        let relay = relay_with(&issuer, 16);
        let late = hold_join(&relay, ID, loser, "late").await;
        let first = hold_join(&relay, ID, winner, "first").await;
        assert!(relay.machine_ids().is_empty(), "both joins are held");

        let mut first = first.release().await;
        wait_online(&relay, ID, "first").await;
        assert_refused(
            late.release().await,
            CloseCode::Policy,
            "computer id registered with another token",
        )
        .await;
        assert_untouched(&relay, ID, "first", &mut first).await;
    }
}

#[tokio::test]
async fn a_static_token_cannot_evict_an_account_that_registered_and_joined() {
    let issuer = FakeIssuer::new(ISSUER);
    let relay = relay_with(&issuer, 16);
    let late = hold_join(&relay, ID, FIRST, "static").await;

    let token = register(&relay, &ada(&issuer), ID).await;
    let mut account = hold_join(&relay, ID, &token, "account")
        .await
        .release()
        .await;
    wait_online(&relay, ID, "account").await;

    assert_refused(
        late.release().await,
        CloseCode::Policy,
        "computer id is registered to an account",
    )
    .await;
    assert_untouched(&relay, ID, "account", &mut account).await;
}

#[tokio::test]
async fn a_static_token_cannot_take_an_id_registered_during_its_upgrade() {
    let issuer = FakeIssuer::new(ISSUER);
    let relay = relay_with(&issuer, 16);
    let late = hold_join(&relay, ID, FIRST, "static").await;
    let token = register(&relay, &ada(&issuer), ID).await;

    // The account's computer is not connected yet: the record alone decides.
    assert_refused(
        late.release().await,
        CloseCode::Policy,
        "computer id is registered to an account",
    )
    .await;
    assert!(relay.machine_ids().is_empty());
    let _account = hold_join(&relay, ID, &token, "account")
        .await
        .release()
        .await;
    wait_online(&relay, ID, "account").await;
}

#[tokio::test]
async fn a_machine_token_revoked_during_the_upgrade_does_not_join() {
    let issuer = FakeIssuer::new(ISSUER);
    let ada = ada(&issuer);

    // Removed from the account.
    let relay = relay_with(&issuer, 16);
    let token = register(&relay, &ada, ID).await;
    let late = hold_join(&relay, ID, &token, "removed").await;
    let path = format!("/v1/machines/{ID}");
    api(&relay, "DELETE", &path, &ada, Value::Null).await;
    assert_refused(
        late.release().await,
        CloseCode::Policy,
        "invalid relay token",
    )
    .await;
    assert!(relay.machine_ids().is_empty());

    // Registered again: the old token must not replace the new session.
    let relay = relay_with(&issuer, 16);
    let old = register(&relay, &ada, ID).await;
    let late = hold_join(&relay, ID, &old, "rotated").await;
    let new = register(&relay, &ada, ID).await;
    let mut current = hold_join(&relay, ID, &new, "current").await.release().await;
    wait_online(&relay, ID, "current").await;
    assert_refused(
        late.release().await,
        CloseCode::Policy,
        "invalid relay token",
    )
    .await;
    assert_untouched(&relay, ID, "current", &mut current).await;
}

#[tokio::test]
async fn a_space_detached_during_its_upgrade_does_not_join() {
    const SPACE: &str = "machine-0002";
    let issuer = FakeIssuer::new(ISSUER);
    let ada = ada(&issuer);
    let relay = relay_with(&issuer, 16);
    register(&relay, &ada, ID).await;
    let body = json!({"id": SPACE, "name": SPACE, "host": ID});
    let space = api(&relay, "POST", "/v1/machines", &ada, body).await;
    let token = space["machine_token"].as_str().unwrap();

    let late = hold_join(&relay, SPACE, token, "space").await;
    let path = format!("/v1/machines/{ID}");
    api(&relay, "DELETE", &path, &ada, Value::Null).await;
    assert_refused(
        late.release().await,
        CloseCode::Policy,
        cua_relay::api::DETACHED_MESSAGE,
    )
    .await;
    assert!(relay.machine_ids().is_empty());
}

#[tokio::test]
async fn the_same_registrant_reconnects_over_its_old_session() {
    let issuer = FakeIssuer::new(ISSUER);
    // A limit of one: the session being replaced does not count against it.
    let relay = relay_with(&issuer, 1);
    let account = register(&relay, &ada(&issuer), "machine-0003").await;
    for (id, token) in [(ID, FIRST), ("machine-0003", account.as_str())] {
        let again = hold_join(&relay, id, token, "again").await;
        let mut old = hold_join(&relay, id, token, "old").await.release().await;
        wait_online(&relay, id, "old").await;

        let mut again = again.release().await;
        wait_online(&relay, id, "again").await;
        tokio::time::timeout(WAIT, ended(&mut old))
            .await
            .expect("the old session ends");
        assert_untouched(&relay, id, "again", &mut again).await;
    }
}

#[tokio::test]
async fn joins_that_upgrade_together_stay_within_the_token_limit() {
    let issuer = FakeIssuer::new(ISSUER);
    let relay = relay_with(&issuer, 1);
    let late = hold_join(&relay, "machine-0002", FIRST, "late").await;
    let mut first = hold_join(&relay, ID, FIRST, "first").await.release().await;
    wait_online(&relay, ID, "first").await;
    assert_refused(
        late.release().await,
        CloseCode::Again,
        "computer limit for this token reached",
    )
    .await;
    assert_untouched(&relay, ID, "first", &mut first).await;
}
