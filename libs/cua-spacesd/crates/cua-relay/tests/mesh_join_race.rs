// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A mesh join is checked before its WebSocket upgrade, and the hello that
//! follows comes when the client likes. These tests hold a join open while
//! its credential is revoked or its id changes hands: the late join is
//! refused and whoever is in keeps running. They also check that revoking a
//! credential ends the connections made with it at once: most run without the
//! coordinator's periodic pass ([`cua_relay::mesh::spawn`]), so nothing else
//! could have.

use std::sync::Arc;
use std::time::Duration;

use axum::http::{self, StatusCode};
use base64::Engine as _;
use cua_mesh::proto::{self, ClientMsg, ServerMsg};
use cua_mesh::{NodeKind, PeerInfo, PublicKey, SecretKey};
use cua_relay::devices::{register_message, session_message, DevicePolicy};
use cua_relay::mesh::{status, MeshStatus};
use cua_relay::oidc::testing::FakeIssuer;
use cua_relay::oidc::{OidcConfig, OidcValidator};
use cua_relay::server::{Relay, RelayConfig};
use futures_util::{SinkExt as _, StreamExt as _};
use ring::signature::KeyPair as _;
use serde_json::{json, Value};
use tokio::io::DuplexStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::WebSocketStream;
use tower::ServiceExt as _;

const ISSUER: &str = "https://auth.test/realms/cua";
const FIRST: &str = "first-static-token";
const SECOND: &str = "second-static-token";
const ID: &str = "machine-0001";
const SPACE: &str = "machine-0002";
const WAIT: Duration = Duration::from_secs(10);
const DEVICE_SESSION: &str = "x-cua-device-session";
/// Close codes 1008 (policy) and 1013 (try again later).
const POLICY: u16 = 1008;
const AGAIN: u16 = 1013;
const REVOKED: &str = "the machine was removed or its token was replaced";

fn config(issuer: &FakeIssuer) -> RelayConfig {
    RelayConfig {
        tokens: vec![FIRST.into(), SECOND.into()],
        oidc: Some(Arc::new(OidcValidator::with_jwks(
            OidcConfig::new(ISSUER),
            issuer.jwks(),
        ))),
        device_enrollment: false,
        ..RelayConfig::default()
    }
}

fn enrolling(issuer: &FakeIssuer) -> RelayConfig {
    RelayConfig {
        device_enrollment: true,
        device_policy: DevicePolicy {
            grace_secs: 0,
            ..DevicePolicy::default()
        },
        ..config(issuer)
    }
}

type Headers = Vec<(&'static str, String)>;

fn machine(id: &str, token: &str) -> Headers {
    vec![
        ("authorization", format!("Bearer {token}")),
        (proto::MACHINE_ID_HEADER, id.into()),
    ]
}

fn client(token: &str) -> Headers {
    vec![("authorization", format!("Bearer {token}"))]
}

type Socket = WebSocketStream<DuplexStream>;

/// Opens a WebSocket to `path` over an in-memory pipe of `pipe` bytes, or
/// returns the status the relay refused it with.
async fn open(
    relay: &Relay,
    path: &str,
    headers: Headers,
    pipe: usize,
) -> Result<Socket, StatusCode> {
    let (ours, theirs) = tokio::io::duplex(pipe);
    let service = hyper_util::service::TowerToHyperService::new(relay.router());
    tokio::spawn(async move {
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(hyper_util::rt::TokioIo::new(theirs), service)
            .with_upgrades()
            .await;
    });
    let mut request = format!("ws://relay.test{path}")
        .into_client_request()
        .unwrap();
    for (name, value) in headers {
        request.headers_mut().insert(name, value.parse().unwrap());
    }
    let connecting = tokio_tungstenite::client_async(request, ours);
    match tokio::time::timeout(WAIT, connecting).await.unwrap() {
        Ok((socket, _)) => Ok(socket),
        Err(WsError::Http(response)) => Err(response.status()),
        Err(e) => panic!("connect: {e}"),
    }
}

/// Joins by HTTPS tunnel, as `cua-spacesd` does.
async fn tunnel(relay: &Relay, id: &str, token: &str) -> Result<Socket, StatusCode> {
    let headers = vec![
        ("authorization", format!("Bearer {token}")),
        (cua_relay::MACHINE_ID_HEADER, id.into()),
        (cua_relay::VERSION_HEADER, "0.0.0".into()),
    ];
    let socket = open(relay, cua_relay::CONNECT_PATH, headers, 64 * 1024).await?;
    eventually("the tunnel is in", || {
        relay.machine_ids().contains(&id.to_owned())
    })
    .await;
    Ok(socket)
}

async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(WAIT, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never: {what}"));
}

/// How the relay ended a connection.
#[derive(Debug, PartialEq, Eq)]
struct Closed(u16, String);

fn closed(code: u16, reason: &str) -> Closed {
    Closed(code, reason.into())
}

/// A connection the relay authenticated and challenged. It has not said hello.
#[derive(Debug)]
struct Challenged {
    socket: Socket,
    server_key: PublicKey,
    nonce: String,
}

/// The next message of `socket`, or how the relay ended it.
async fn next(socket: &mut Socket) -> Result<ServerMsg, Closed> {
    loop {
        match tokio::time::timeout(WAIT, socket.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => return Ok(serde_json::from_str(&t).unwrap()),
            Ok(Some(Ok(Message::Close(Some(f))))) => {
                return Err(Closed(f.code.into(), f.reason.to_string()))
            }
            Ok(Some(Ok(_))) => {}
            Ok(end) => return Err(Closed(0, format!("no close frame: {end:?}"))),
            Err(_) => panic!("the relay said nothing"),
        }
    }
}

async fn challenged(relay: &Relay, headers: Headers) -> Result<Challenged, StatusCode> {
    challenged_over(relay, headers, 64 * 1024).await
}

async fn challenged_over(
    relay: &Relay,
    headers: Headers,
    pipe: usize,
) -> Result<Challenged, StatusCode> {
    let mut socket = open(relay, proto::CONNECT_PATH, headers, pipe).await?;
    match next(&mut socket).await {
        Ok(ServerMsg::Challenge {
            server_key, nonce, ..
        }) => Ok(Challenged {
            socket,
            server_key,
            nonce,
        }),
        other => panic!("no challenge: {other:?}"),
    }
}

impl Challenged {
    async fn say_hello(&mut self, kind: NodeKind, key: &SecretKey) {
        let hello = ClientMsg::Hello {
            version: proto::VERSION,
            kind,
            node_key: key.public(),
            disco_key: SecretKey::generate().public(),
            quic_pin: "0".repeat(64),
            name: "node".into(),
            endpoints: Vec::new(),
            proof: proto::hello_proof(key, &self.server_key, &self.nonce),
            ephemeral: false,
        };
        let hello = serde_json::to_string(&hello).unwrap();
        self.socket.send(Message::Text(hello)).await.unwrap();
    }

    /// Says hello and waits until the relay lets the node in (it answers a
    /// ping only from there on) or ends the connection.
    async fn hello(mut self, kind: NodeKind, key: &SecretKey) -> Result<Node, Closed> {
        self.say_hello(kind, key).await;
        self.settle(key).await
    }

    async fn settle(mut self, key: &SecretKey) -> Result<Node, Closed> {
        let mut netmaps = Vec::new();
        let ping = serde_json::to_string(&ClientMsg::Ping).unwrap();
        let _ = self.socket.send(Message::Text(ping)).await;
        loop {
            match next(&mut self.socket).await? {
                ServerMsg::Pong => break,
                ServerMsg::Netmap { peers } => netmaps.push(peers),
                ServerMsg::Welcome { .. } => {}
                other => panic!("unexpected: {other:?}"),
            }
        }
        Ok(Node {
            socket: self.socket,
            key: key.public(),
            netmaps,
        })
    }
}

/// A node that is in.
struct Node {
    socket: Socket,
    key: PublicKey,
    netmaps: Vec<Vec<PeerInfo>>,
}

impl Node {
    /// How the relay ends this node's connection, past anything queued.
    async fn end(&mut self) -> Closed {
        loop {
            if let Err(closed) = next(&mut self.socket).await {
                return closed;
            }
        }
    }

    /// Still connected and answered.
    async fn assert_in(&mut self) {
        let ping = serde_json::to_string(&ClientMsg::Ping).unwrap();
        self.socket.send(Message::Text(ping)).await.unwrap();
        loop {
            match next(&mut self.socket).await.expect("still in") {
                ServerMsg::Pong => return,
                ServerMsg::Netmap { peers } => self.netmaps.push(peers),
                _ => {}
            }
        }
    }

    /// The next network map the relay sent this node.
    async fn next_map(&mut self) -> Vec<PeerInfo> {
        if !self.netmaps.is_empty() {
            return self.netmaps.remove(0);
        }
        loop {
            if let ServerMsg::Netmap { peers } = next(&mut self.socket).await.unwrap() {
                return peers;
            }
        }
    }

    /// Reads maps until `done` accepts one.
    async fn map_until(&mut self, done: impl Fn(&[PeerInfo]) -> bool) -> Vec<PeerInfo> {
        loop {
            let map = self.next_map().await;
            if done(&map) {
                return map;
            }
        }
    }
}

async fn join(relay: &Relay, headers: Headers, kind: NodeKind) -> Node {
    challenged(relay, headers)
        .await
        .unwrap()
        .hello(kind, &SecretKey::generate())
        .await
        .unwrap()
}

/// Where a join is held while something else happens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    /// Authenticated, before its hello.
    BeforeHello,
    /// In the registry, before its connection counts: the welcome does not
    /// fit the pipe, and nobody reads it.
    BeforeLive,
}

const POINTS: [Held; 2] = [Held::BeforeHello, Held::BeforeLive];

struct HeldJoin {
    join: Challenged,
    key: SecretKey,
    kind: NodeKind,
    at: Held,
}

async fn hold(relay: &Relay, headers: Headers, kind: NodeKind, at: Held) -> HeldJoin {
    let mut join = challenged_over(relay, headers, 64).await.unwrap();
    let key = SecretKey::generate();
    if at == Held::BeforeLive {
        let before = status(relay).nodes;
        join.say_hello(kind, &key).await;
        eventually("the node is registered", || {
            status(relay).nodes == before + 1
        })
        .await;
    }
    HeldJoin {
        join,
        key,
        kind,
        at,
    }
}

impl HeldJoin {
    async fn release(self) -> Result<Node, Closed> {
        match self.at {
            Held::BeforeHello => self.join.hello(self.kind, &self.key).await,
            Held::BeforeLive => self.join.settle(&self.key).await,
        }
    }

    async fn assert_refused(self, code: u16, reason: &str) {
        let at = self.at;
        match self.release().await {
            Err(end) => assert_eq!(end, closed(code, reason), "{at:?}"),
            Ok(_) => panic!("{at:?}: the join was let in"),
        }
    }
}

async fn call(
    relay: &Relay,
    method: &str,
    path: &str,
    headers: &Headers,
    body: Value,
) -> (StatusCode, Value) {
    let mut request = http::Request::builder()
        .method(method)
        .uri(path)
        .header(http::header::CONTENT_TYPE, "application/json");
    for (name, value) in headers {
        request = request.header(*name, value);
    }
    let request = request
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    let response = relay.router().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    (
        status,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    )
}

async fn api(relay: &Relay, method: &str, path: &str, who: &Headers, body: Value) -> Value {
    let (status, answer) = call(relay, method, path, who, body).await;
    assert!(status.is_success(), "{method} {path}: {status} {answer}");
    answer
}

/// Registers `id` (a Space of `host` when given); returns its machine token.
async fn register(relay: &Relay, who: &Headers, id: &str, host: Option<&str>) -> String {
    let mut body = json!({"id": id, "name": id});
    if let Some(host) = host {
        body["host"] = json!(host);
    }
    api(relay, "POST", "/v1/machines", who, body).await["machine_token"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn remove(relay: &Relay, who: &Headers, id: &str) {
    let path = format!("/v1/machines/{id}");
    api(relay, "DELETE", &path, who, Value::Null).await;
}

fn account(issuer: &FakeIssuer, sub: &str) -> Headers {
    client(&issuer.token(sub, Some(&format!("{sub}@example.test")), "cua-relay", 600))
}

/// Enrolls a device of `sub`: its id, and the headers of its calls.
async fn enroll(
    relay: &Relay,
    issuer: &FakeIssuer,
    sub: &str,
    platform: &str,
) -> (String, Headers) {
    let ts = cua_relay::assertion::now_secs();
    issuer.set_auth_time(sub, ts as i64);
    let mut who = account(issuer, sub);
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let rng = ring::rand::SystemRandom::new();
    let alg = &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING;
    let pkcs8 = ring::signature::EcdsaKeyPair::generate_pkcs8(alg, &rng).unwrap();
    let pair = ring::signature::EcdsaKeyPair::from_pkcs8(alg, pkcs8.as_ref(), &rng).unwrap();
    let id = cua_relay::devices::device_id(pair.public_key().as_ref());
    let sign = |m: &str| b64.encode(pair.sign(&rng, m.as_bytes()).unwrap().as_ref());
    let body = json!({
        "public_key": b64.encode(pair.public_key().as_ref()),
        "name": platform,
        "platform": platform,
        // One computer: a new key of it replaces the old device.
        "machine_id": format!("{sub}-{platform}-hardware"),
        "ts": ts,
        "sig": sign(&register_message(&id, ts)),
        "bootstrap": true,
    });
    api(relay, "POST", "/v1/devices", &who, body).await;
    let body = json!({"device_id": id, "ts": ts, "sig": sign(&session_message(&id, ts))});
    let opened = api(relay, "POST", "/v1/devices/session", &who, body).await;
    who.push((DEVICE_SESSION, opened["session"].as_str().unwrap().into()));
    (id, who)
}

/// `(nodes in the registry, connections)`.
fn counts(relay: &Relay) -> (usize, usize) {
    let MeshStatus {
        nodes, connected, ..
    } = status(relay);
    (nodes, connected)
}

fn keys(map: &[PeerInfo]) -> Vec<PublicKey> {
    map.iter().map(|p| p.node_key).collect()
}

// Machine ids that change accounts.

#[tokio::test]
async fn an_id_two_accounts_used_never_mixes_their_maps() {
    let issuer = FakeIssuer::new(ISSUER);
    let relay = Relay::new(config(&issuer));
    cua_relay::mesh::spawn(&relay);
    let (ada, bob) = (account(&issuer, "ada"), account(&issuer, "bob"));

    let old = register(&relay, &ada, ID, None).await;
    let mut ada_machine = join(&relay, machine(ID, &old), NodeKind::Machine).await;
    let mut ada_client = join(&relay, ada.clone(), NodeKind::Client).await;
    let map = ada_client.map_until(|m| !m.is_empty()).await;
    assert_eq!(keys(&map), [ada_machine.key]);
    let late = hold(
        &relay,
        machine(ID, &old),
        NodeKind::Machine,
        Held::BeforeHello,
    )
    .await;

    remove(&relay, &ada, ID).await;
    let new = register(&relay, &bob, ID, None).await;
    assert_eq!(
        ada_machine.end().await,
        closed(proto::CLOSE_ERASED, REVOKED)
    );
    late.assert_refused(proto::CLOSE_ERASED, REVOKED).await;

    let mut bob_machine = join(&relay, machine(ID, &new), NodeKind::Machine).await;
    let mut bob_client = join(&relay, bob, NodeKind::Client).await;
    let map = bob_client.map_until(|m| !m.is_empty()).await;
    assert_eq!(keys(&map), [bob_machine.key]);
    let map = bob_machine.map_until(|m| !m.is_empty()).await;
    assert_eq!(keys(&map), [bob_client.key]);
    assert_eq!(map[0].grant.as_ref().unwrap().account, "bob");
    // Ada's client lost her machine and never hears of Bob's.
    ada_client.map_until(|m| m.is_empty()).await;
    let mut ada_again = join(&relay, ada, NodeKind::Client).await;
    assert_eq!(keys(&ada_again.next_map().await), []);
}

#[tokio::test]
async fn a_stale_node_on_disk_is_not_matched_to_the_ids_new_account() {
    let issuer = FakeIssuer::new(ISSUER);
    let dir = tempfile::tempdir().unwrap();
    let with_state = || RelayConfig {
        state_file: Some(dir.path().join("state.json")),
        ..config(&issuer)
    };
    let registry = dir.path().join("state.mesh.json");
    let (ada, bob) = (account(&issuer, "ada"), account(&issuer, "bob"));
    let stale = {
        let relay = Relay::new(with_state());
        cua_relay::mesh::spawn(&relay);
        let token = register(&relay, &ada, ID, None).await;
        join(&relay, machine(ID, &token), NodeKind::Machine).await;
        let stale = std::fs::read(&registry).unwrap();
        remove(&relay, &ada, ID).await;
        register(&relay, &bob, ID, None).await;
        stale
    };
    // Past any write of the first relay still on its way.
    tokio::time::sleep(Duration::from_millis(600)).await;
    // As an older relay, or one that crashed, left it.
    std::fs::write(&registry, stale).unwrap();
    let relay = Relay::new(with_state());
    cua_relay::mesh::spawn(&relay);
    assert_eq!(counts(&relay), (1, 0), "ada's node is back");
    for who in [&ada, &bob] {
        let mut node = join(&relay, who.clone(), NodeKind::Client).await;
        assert_eq!(keys(&node.next_map().await), []);
    }
}

// Credentials revoked while a join is held.

#[tokio::test]
async fn a_machine_token_revoked_during_the_join_does_not_get_in() {
    let issuer = FakeIssuer::new(ISSUER);
    let ada = account(&issuer, "ada");
    for at in POINTS {
        // Registered again.
        let relay = Relay::new(config(&issuer));
        let old = register(&relay, &ada, ID, None).await;
        let late = hold(&relay, machine(ID, &old), NodeKind::Machine, at).await;
        let new = register(&relay, &ada, ID, None).await;
        let mut current = join(&relay, machine(ID, &new), NodeKind::Machine).await;
        late.assert_refused(proto::CLOSE_ERASED, REVOKED).await;
        current.assert_in().await;
        assert_eq!(counts(&relay), (1, 1), "{at:?}");

        // Removed.
        let relay = Relay::new(config(&issuer));
        let token = register(&relay, &ada, ID, None).await;
        let late = hold(&relay, machine(ID, &token), NodeKind::Machine, at).await;
        remove(&relay, &ada, ID).await;
        late.assert_refused(proto::CLOSE_ERASED, REVOKED).await;
        assert_eq!(counts(&relay), (0, 0), "{at:?}");
    }
}

#[tokio::test]
async fn a_space_detached_during_the_join_does_not_get_in() {
    let issuer = FakeIssuer::new(ISSUER);
    let ada = account(&issuer, "ada");
    for at in POINTS {
        let relay = Relay::new(config(&issuer));
        register(&relay, &ada, ID, None).await;
        let token = register(&relay, &ada, SPACE, Some(ID)).await;
        let late = hold(&relay, machine(SPACE, &token), NodeKind::Machine, at).await;
        remove(&relay, &ada, ID).await;
        late.assert_refused(proto::CLOSE_ERASED, cua_relay::api::DETACHED_MESSAGE)
            .await;
        assert_eq!(counts(&relay), (0, 0), "{at:?}");
        // Nor does it connect afterwards.
        let again = challenged(&relay, machine(SPACE, &token)).await;
        assert_eq!(again.err(), Some(StatusCode::FORBIDDEN));
    }
}

#[tokio::test]
async fn a_device_revoked_during_the_join_does_not_get_in() {
    let issuer = FakeIssuer::new(ISSUER);
    for at in POINTS {
        let relay = Relay::new(enrolling(&issuer));
        let (_, desk) = enroll(&relay, &issuer, "ada", "macos").await;
        let (lost, laptop) = enroll(&relay, &issuer, "ada", "linux").await;
        let late = hold(&relay, laptop, NodeKind::Client, at).await;
        let path = format!("/v1/devices/{lost}");
        api(&relay, "DELETE", &path, &desk, Value::Null).await;
        late.assert_refused(
            proto::CLOSE_DEVICE,
            "the device is no longer enrolled or was revoked",
        )
        .await;
        assert_eq!(counts(&relay), (0, 0), "{at:?}");
    }
}

#[cfg(feature = "hosted")]
#[tokio::test]
async fn an_account_erased_during_the_join_is_not_recorded_again() {
    let issuer = FakeIssuer::new(ISSUER);
    let internal: Headers = vec![("authorization", "Bearer internal-secret".into())];
    for at in POINTS {
        let dir = tempfile::tempdir().unwrap();
        // Without enrolled devices nothing but the erasure itself says no.
        let relay = Relay::new(RelayConfig {
            state_file: Some(dir.path().join("state.json")),
            org_access: cua_relay::org_access::OrgAccessConfig {
                internal_token: Some("internal-secret".into()),
                ..Default::default()
            },
            ..config(&issuer)
        });
        cua_relay::mesh::spawn(&relay);
        let sub = "ada-sub-7f3a";
        let late = hold(&relay, account(&issuer, sub), NodeKind::Client, at).await;
        let mut bob = join(&relay, account(&issuer, "bob"), NodeKind::Client).await;
        let path = format!("/internal/v1/accounts/{sub}");
        api(&relay, "DELETE", &path, &internal, Value::Null).await;
        late.assert_refused(proto::CLOSE_ERASED, ERASED).await;
        bob.assert_in().await;
        assert_eq!(counts(&relay), (1, 1), "{at:?}");
        // Another registry write must not bring it back either.
        join(&relay, account(&issuer, "cy"), NodeKind::Client).await;
        relay.flush_state().await;
        let mut files = 0;
        for file in std::fs::read_dir(dir.path()).unwrap() {
            let file = file.unwrap().path();
            if file.is_file() {
                files += 1;
                let raw = std::fs::read(&file).unwrap();
                let raw = String::from_utf8_lossy(&raw);
                assert!(!raw.contains(sub), "{at:?}: {} names it", file.display());
            }
        }
        assert!(files > 0);
    }
}

const ERASED: &str = "the account was erased";

/// The mesh registry on disk, once everything so far is in it.
async fn registry(relay: &Relay, dir: &std::path::Path) -> String {
    assert!(relay.mesh().persist().await);
    std::fs::read_to_string(dir.join("state.mesh.json")).unwrap()
}

#[tokio::test]
async fn an_account_being_erased_stays_out_of_the_mesh() {
    let issuer = FakeIssuer::new(ISSUER);
    let dir = tempfile::tempdir().unwrap();
    let relay = Relay::new(RelayConfig {
        state_file: Some(dir.path().join("state.json")),
        ..enrolling(&issuer)
    });
    cua_relay::mesh::spawn(&relay);
    let sub = "ada-sub-7f3a";
    let (_, ada) = enroll(&relay, &issuer, sub, "macos").await;
    let token = register(&relay, &ada, ID, None).await;
    let mut late = Vec::new();
    for at in POINTS {
        late.push(hold(&relay, ada.clone(), NodeKind::Client, at).await);
    }
    let late_machine = hold(
        &relay,
        machine(ID, &token),
        NodeKind::Machine,
        Held::BeforeHello,
    )
    .await;

    // Two erasures at once: the account stays out until both are done. Its
    // device and its machine are still known, as they are between the steps
    // of an erasure.
    let first = relay.begin_erase(sub);
    let second = relay.begin_erase(sub);
    let refused = Some(StatusCode::UNAUTHORIZED);
    let door = &relay;
    let connect = |headers: Headers| async move { challenged(door, headers).await.err() };
    assert_eq!(connect(ada.clone()).await, refused, "before the mesh");
    relay.mesh().erase_account(sub, &[]).unwrap();
    assert_eq!(connect(ada.clone()).await, refused, "after the mesh");
    assert_eq!(connect(machine(ID, &token)).await, refused);
    drop(first);
    assert_eq!(connect(ada.clone()).await, refused, "one still runs");
    for late in late {
        late.assert_refused(proto::CLOSE_ERASED, ERASED).await;
    }
    late_machine
        .assert_refused(proto::CLOSE_ERASED, ERASED)
        .await;
    assert_eq!(counts(&relay), (0, 0));

    // Nobody else is kept out, and their joins write nothing of the account.
    let (_, bob) = enroll(&relay, &issuer, "bob", "linux").await;
    let mut bob = join(&relay, bob, NodeKind::Client).await;
    let raw = registry(&relay, dir.path()).await;
    assert!(raw.contains("bob") && !raw.contains(sub), "{raw}");
    bob.assert_in().await;

    // An erasure that gave up lets go of the account.
    drop(second);
    join(&relay, ada, NodeKind::Client).await;
}

#[cfg(feature = "hosted")]
#[tokio::test]
async fn an_account_token_from_before_the_erasure_is_refused_after_it() {
    let issuer = FakeIssuer::new(ISSUER);
    let internal: Headers = vec![("authorization", "Bearer internal-secret".into())];
    let sub = "ada-sub-7f3a";
    let unenrolled = [
        // Enrollment off, and enrollment in its grace period.
        config(&issuer),
        RelayConfig {
            device_enrollment: true,
            device_policy: DevicePolicy {
                grace_secs: 3600,
                ..DevicePolicy::default()
            },
            ..config(&issuer)
        },
    ];
    for unenrolled in unenrolled {
        let dir = tempfile::tempdir().unwrap();
        let with_state = || RelayConfig {
            state_file: Some(dir.path().join("state.json")),
            org_access: cua_relay::org_access::OrgAccessConfig {
                internal_token: Some("internal-secret".into()),
                ..Default::default()
            },
            ..unenrolled.clone()
        };
        let relay = Relay::new(with_state());
        cua_relay::mesh::spawn(&relay);
        let old = account(&issuer, sub);
        join(&relay, account(&issuer, "bob"), NodeKind::Client).await;
        // The relay never met the account: the erasure counts for it too.
        let path = format!("/internal/v1/accounts/{sub}");
        api(&relay, "DELETE", &path, &internal, Value::Null).await;
        let again = challenged(&relay, old.clone()).await;
        assert_eq!(again.err(), Some(StatusCode::UNAUTHORIZED));
        let raw = registry(&relay, dir.path()).await;
        assert!(raw.contains("bob") && !raw.contains(sub), "{raw}");
        relay.flush_state().await;

        // Nor after a restart.
        let relay = Relay::new(with_state());
        cua_relay::mesh::spawn(&relay);
        let again = challenged(&relay, old).await;
        assert_eq!(again.err(), Some(StatusCode::UNAUTHORIZED));
        // Tokens carry whole seconds: one from a later second is a new
        // sign-in.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        join(&relay, account(&issuer, sub), NodeKind::Client).await;
    }
}

// Static relay tokens.

/// Pairs `client` with the static machine `node` is.
async fn pair(client: &mut Node, node: &mut Node, id: &str) {
    let send = |msg: ClientMsg| Message::Text(serde_json::to_string(&msg).unwrap());
    let request = ClientMsg::Pair {
        machine_id: id.into(),
        ts: 0,
        proof: "0".repeat(64),
    };
    client.socket.send(send(request)).await.unwrap();
    let request_id = loop {
        if let ServerMsg::PairRequest { request_id, .. } = next(&mut node.socket).await.unwrap() {
            break request_id;
        }
    };
    let reply = ClientMsg::PairReply {
        request_id,
        accept: true,
        reason: String::new(),
    };
    node.socket.send(send(reply)).await.unwrap();
    loop {
        if let ServerMsg::PairResult { ok, .. } = next(&mut client.socket).await.unwrap() {
            assert!(ok);
            return;
        }
    }
}

#[tokio::test]
async fn a_node_key_that_changes_tokens_leaves_its_old_pairings() {
    let issuer = FakeIssuer::new(ISSUER);
    // Under the same id, and under another.
    for new_id in [ID, SPACE] {
        let dir = tempfile::tempdir().unwrap();
        let relay_with = |token: &str| {
            let relay = Relay::new(RelayConfig {
                tokens: vec![token.into()],
                state_file: Some(dir.path().join("state.json")),
                ..config(&issuer)
            });
            cua_relay::mesh::spawn(&relay);
            relay
        };
        let key = SecretKey::generate();
        let join_as = |relay: Relay, id: &'static str, token: &'static str| {
            let key = &key;
            async move {
                let late = challenged(&relay, machine(id, token)).await.unwrap();
                late.hello(NodeKind::Machine, key).await.unwrap()
            }
        };
        let relay = relay_with(FIRST);
        let mut node = join_as(relay.clone(), ID, FIRST).await;
        let mut client = join(&relay, Vec::new(), NodeKind::Client).await;
        pair(&mut client, &mut node, ID).await;
        assert_eq!(status(&relay).pairings, 1);

        // The same token keeps them.
        let relay = relay_with(FIRST);
        join_as(relay.clone(), ID, FIRST).await;
        assert_eq!(status(&relay).pairings, 1);

        // The machine is set up again with the relay's new token.
        let relay = relay_with(SECOND);
        join_as(relay.clone(), new_id, SECOND).await;
        assert_eq!(status(&relay).pairings, 0);
        let raw = registry(&relay, dir.path()).await;
        assert!(raw.contains("\"pairs\":[]"), "{raw}");
    }
}

#[tokio::test]
async fn a_static_token_cannot_take_a_machine_from_another() {
    let issuer = FakeIssuer::new(ISSUER);
    let reason = "machine id joined with another token";
    for (winner, loser) in [(FIRST, SECOND), (SECOND, FIRST)] {
        let relay = Relay::new(config(&issuer));
        let late = hold(
            &relay,
            machine(ID, loser),
            NodeKind::Machine,
            Held::BeforeHello,
        )
        .await;
        let mut first = join(&relay, machine(ID, winner), NodeKind::Machine).await;
        late.assert_refused(POLICY, reason).await;
        first.assert_in().await;
        assert_eq!(counts(&relay), (1, 1));
        // From now on it is refused at the door.
        let again = challenged(&relay, machine(ID, loser)).await;
        assert_eq!(again.err(), Some(StatusCode::CONFLICT));

        // The same with the first computer on a tunnel only.
        let relay = Relay::new(config(&issuer));
        let late = hold(
            &relay,
            machine(ID, loser),
            NodeKind::Machine,
            Held::BeforeHello,
        )
        .await;
        let _tunnel = tunnel(&relay, ID, winner).await.unwrap();
        late.assert_refused(POLICY, reason).await;
        assert_eq!(relay.machine_ids(), [ID]);
        assert_eq!(counts(&relay), (0, 0));
    }
}

#[tokio::test]
async fn a_static_token_cannot_join_as_an_id_registered_meanwhile() {
    let issuer = FakeIssuer::new(ISSUER);
    let ada = account(&issuer, "ada");
    for at in POINTS {
        let relay = Relay::new(config(&issuer));
        let late = hold(&relay, machine(ID, FIRST), NodeKind::Machine, at).await;
        let token = register(&relay, &ada, ID, None).await;
        let mut current = join(&relay, machine(ID, &token), NodeKind::Machine).await;
        late.assert_refused(POLICY, "machine id is registered to an account")
            .await;
        current.assert_in().await;
        assert_eq!(counts(&relay), (1, 1), "{at:?}");
    }
}

#[tokio::test]
async fn a_computer_on_the_mesh_only_keeps_its_id() {
    let issuer = FakeIssuer::new(ISSUER);
    let relay = Relay::new(config(&issuer));
    let mut node = join(&relay, machine(ID, FIRST), NodeKind::Machine).await;

    // Not by tunnel with another token, nor by an account.
    let refused = tunnel(&relay, ID, SECOND).await;
    assert_eq!(refused.err(), Some(StatusCode::CONFLICT));
    let body = json!({"id": ID, "name": ID});
    let ada = account(&issuer, "ada");
    let (status, answer) = call(&relay, "POST", "/v1/machines", &ada, body).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    node.assert_in().await;
    // Its own token's tunnel is welcome.
    let _tunnel = tunnel(&relay, ID, FIRST).await.unwrap();
    node.assert_in().await;
}

#[tokio::test]
async fn an_account_may_register_the_id_of_a_static_computer_that_left() {
    let issuer = FakeIssuer::new(ISSUER);
    let relay = Relay::new(config(&issuer));
    let node = join(&relay, machine(ID, FIRST), NodeKind::Machine).await;
    drop(node);
    eventually("the computer left", || counts(&relay) == (1, 0)).await;
    let token = register(&relay, &account(&issuer, "ada"), ID, None).await;
    assert_eq!(
        counts(&relay),
        (0, 0),
        "nothing static is left under the id"
    );
    join(&relay, machine(ID, &token), NodeKind::Machine).await;
}

#[tokio::test]
async fn the_token_limit_counts_tunnels_and_mesh_nodes_once() {
    let issuer = FakeIssuer::new(ISSUER);
    let one_each = || {
        Relay::new(RelayConfig {
            max_machines_per_token: 1,
            ..config(&issuer)
        })
    };
    let relay = one_each();
    let late = hold(
        &relay,
        machine(SPACE, FIRST),
        NodeKind::Machine,
        Held::BeforeHello,
    )
    .await;
    let mut node = join(&relay, machine(ID, FIRST), NodeKind::Machine).await;
    late.assert_refused(AGAIN, "machine limit for this token reached")
        .await;
    let refused = tunnel(&relay, SPACE, FIRST).await;
    assert_eq!(refused.err(), Some(StatusCode::TOO_MANY_REQUESTS));
    // The same computer by tunnel is not a second one, nor is another token's.
    let _tunnel = tunnel(&relay, ID, FIRST).await.unwrap();
    join(&relay, machine(SPACE, SECOND), NodeKind::Machine).await;
    node.assert_in().await;

    let relay = one_each();
    let _tunnel = tunnel(&relay, ID, FIRST).await.unwrap();
    let refused = challenged(&relay, machine(SPACE, FIRST)).await;
    assert_eq!(refused.err(), Some(StatusCode::TOO_MANY_REQUESTS));
}

#[tokio::test]
async fn a_static_claim_follows_the_token_not_its_place_in_the_configuration() {
    let issuer = FakeIssuer::new(ISSUER);
    let dir = tempfile::tempdir().unwrap();
    let relay_with = |tokens: &[&str]| {
        let relay = Relay::new(RelayConfig {
            tokens: tokens.iter().map(|t| (*t).to_owned()).collect(),
            state_file: Some(dir.path().join("state.json")),
            ..config(&issuer)
        });
        cua_relay::mesh::spawn(&relay);
        relay
    };
    let relay = relay_with(&[FIRST, SECOND]);
    join(&relay, machine(ID, SECOND), NodeKind::Machine).await;
    let raw = std::fs::read_to_string(dir.path().join("state.mesh.json")).unwrap();
    assert!(raw.contains(ID) && !raw.contains(SECOND), "{raw}");

    // The first token now stands where the second did.
    let relay = relay_with(&[SECOND, FIRST]);
    let refused = challenged(&relay, machine(ID, FIRST)).await;
    assert_eq!(refused.err(), Some(StatusCode::CONFLICT));
    join(&relay, machine(ID, SECOND), NodeKind::Machine).await;

    // A token the relay no longer accepts claims nothing.
    let relay = relay_with(&[FIRST]);
    join(&relay, machine(ID, FIRST), NodeKind::Machine).await;
    assert_eq!(status(&relay).nodes, 1);
}

#[tokio::test]
async fn a_machine_that_comes_back_with_a_new_key_ends_its_old_connection() {
    let issuer = FakeIssuer::new(ISSUER);
    let relay = Relay::new(config(&issuer));
    let token = register(&relay, &account(&issuer, "ada"), SPACE, None).await;
    for (i, (id, token)) in [(ID, FIRST), (SPACE, token.as_str())]
        .into_iter()
        .enumerate()
    {
        let mut old = join(&relay, machine(id, token), NodeKind::Machine).await;
        let mut new = join(&relay, machine(id, token), NodeKind::Machine).await;
        assert_eq!(
            old.end().await,
            closed(
                proto::CLOSE_REPLACED,
                "replaced: this machine connected with a new node key"
            )
        );
        new.assert_in().await;
        assert_eq!(counts(&relay), (i + 1, 1));
        drop(new);
        eventually("it left", || status(&relay).connected == 0).await;
    }
}

// Connections already in when their credential goes.

#[tokio::test]
async fn a_connected_machine_is_cut_when_its_token_goes() {
    let issuer = FakeIssuer::new(ISSUER);
    let ada = account(&issuer, "ada");
    let relay = Relay::new(config(&issuer));

    // Registered again.
    let token = register(&relay, &ada, ID, None).await;
    let mut node = join(&relay, machine(ID, &token), NodeKind::Machine).await;
    let token = register(&relay, &ada, ID, None).await;
    assert_eq!(counts(&relay), (0, 0), "gone with the answer");
    assert_eq!(node.end().await, closed(proto::CLOSE_ERASED, REVOKED));

    // Its computer removed: the Space is detached, the computer deleted.
    let mut host = join(&relay, machine(ID, &token), NodeKind::Machine).await;
    let space = register(&relay, &ada, SPACE, Some(ID)).await;
    let mut space = join(&relay, machine(SPACE, &space), NodeKind::Machine).await;
    remove(&relay, &ada, ID).await;
    assert_eq!(counts(&relay), (0, 0), "gone with the answer");
    assert_eq!(host.end().await, closed(proto::CLOSE_ERASED, REVOKED));
    assert_eq!(space.end().await, closed(proto::CLOSE_ERASED, REVOKED));
}

#[tokio::test]
async fn a_cut_connection_ends_even_if_the_node_ignores_the_close() {
    let issuer = FakeIssuer::new(ISSUER);
    let ada = account(&issuer, "ada");
    let relay = Relay::new(config(&issuer));
    let token = register(&relay, &ada, ID, None).await;
    let mut node = join(&relay, machine(ID, &token), NodeKind::Machine).await;
    remove(&relay, &ada, ID).await;
    // Below the WebSocket: a node that never answers a close frame.
    let raw = node.socket.get_mut();
    let mut rest = Vec::new();
    let read = tokio::io::AsyncReadExt::read_to_end(raw, &mut rest);
    tokio::time::timeout(WAIT, read)
        .await
        .expect("the relay hangs up")
        .unwrap();
}

#[tokio::test]
async fn a_connected_device_is_cut_when_it_is_revoked_or_replaced() {
    let issuer = FakeIssuer::new(ISSUER);
    let relay = Relay::new(enrolling(&issuer));
    let cut = || {
        closed(
            proto::CLOSE_DEVICE,
            "the device is no longer enrolled or was revoked",
        )
    };
    let (_, desk) = enroll(&relay, &issuer, "ada", "macos").await;
    let mut desk_node = join(&relay, desk.clone(), NodeKind::Client).await;
    let (_, bob) = enroll(&relay, &issuer, "bob", "linux").await;
    let mut bob_node = join(&relay, bob, NodeKind::Client).await;

    let (lost, laptop) = enroll(&relay, &issuer, "ada", "linux").await;
    let mut laptop_node = join(&relay, laptop, NodeKind::Client).await;
    let path = format!("/v1/devices/{lost}");
    api(&relay, "DELETE", &path, &desk, Value::Null).await;
    assert_eq!(counts(&relay), (2, 2), "gone with the answer");
    assert_eq!(laptop_node.end().await, cut());

    // A new key of the same computer replaces the old device.
    let (_, old_key) = enroll(&relay, &issuer, "ada", "windows").await;
    let mut old_node = join(&relay, old_key, NodeKind::Client).await;
    enroll(&relay, &issuer, "ada", "windows").await;
    assert_eq!(counts(&relay), (2, 2), "gone with the answer");
    assert_eq!(old_node.end().await, cut());

    desk_node.assert_in().await;
    bob_node.assert_in().await;
}

#[tokio::test]
async fn the_phone_kill_switch_cuts_every_phone_and_no_computer() {
    let issuer = FakeIssuer::new(ISSUER);
    let hub = cua_push::PushHub::new(
        cua_push::Registry::in_memory(),
        Arc::new(cua_push::MockProvider::new()),
    );
    let relay = Relay::new(RelayConfig {
        push: Some(cua_relay::push_api::PushConfig::new(Arc::new(hub))),
        ..enrolling(&issuer)
    });
    let (_, desk) = enroll(&relay, &issuer, "ada", "macos").await;
    let mut desk_node = join(&relay, desk.clone(), NodeKind::Client).await;
    let mut phones = Vec::new();
    for platform in ["ios", "android"] {
        let (_, phone) = enroll(&relay, &issuer, "ada", platform).await;
        phones.push(join(&relay, phone, NodeKind::Client).await);
    }
    assert_eq!(counts(&relay), (3, 3));
    let revoked = api(
        &relay,
        "POST",
        "/v1/devices/revoke-phones",
        &desk,
        json!({}),
    )
    .await;
    assert_eq!(revoked["revoked"].as_array().unwrap().len(), 2);
    assert_eq!(counts(&relay), (1, 1), "gone with the answer");
    for phone in &mut phones {
        assert_eq!(phone.end().await.0, proto::CLOSE_DEVICE);
    }
    desk_node.assert_in().await;
}

#[tokio::test]
async fn another_machines_answer_does_not_use_up_a_pairing_request() {
    let issuer = FakeIssuer::new(ISSUER);
    let relay = Relay::new(config(&issuer));
    let mut asked = join(&relay, machine(ID, FIRST), NodeKind::Machine).await;
    let mut other = join(&relay, machine(SPACE, SECOND), NodeKind::Machine).await;
    let mut client = join(&relay, Vec::new(), NodeKind::Client).await;
    let send = |msg: ClientMsg| Message::Text(serde_json::to_string(&msg).unwrap());
    let request = ClientMsg::Pair {
        machine_id: ID.into(),
        ts: 0,
        proof: "0".repeat(64),
    };
    client.socket.send(send(request)).await.unwrap();
    let request_id = loop {
        if let ServerMsg::PairRequest { request_id, .. } = next(&mut asked.socket).await.unwrap() {
            break request_id;
        }
    };
    let reply = |accept| ClientMsg::PairReply {
        request_id: request_id.clone(),
        accept,
        reason: String::new(),
    };
    for accept in [false, true] {
        other.socket.send(send(reply(accept))).await.unwrap();
    }
    other.assert_in().await;
    assert_eq!(status(&relay).pairings, 0);
    asked.socket.send(send(reply(true))).await.unwrap();
    loop {
        if let ServerMsg::PairResult { ok, machine_id, .. } =
            next(&mut client.socket).await.unwrap()
        {
            assert!(ok);
            assert_eq!(machine_id, ID);
            break;
        }
    }
    assert_eq!(status(&relay).pairings, 1);
}

// The relay's own limits.

#[tokio::test]
async fn an_account_looping_with_new_keys_stops_growing_the_registry() {
    const LIMIT: usize = cua_relay::mesh::MAX_NEW_NODES_PER_WINDOW;
    let issuer = FakeIssuer::new(ISSUER);
    let dir = tempfile::tempdir().unwrap();
    let relay = Relay::new(RelayConfig {
        state_file: Some(dir.path().join("relay.json")),
        ..config(&issuer)
    });
    cua_relay::mesh::spawn(&relay);
    let ada = account(&issuer, "ada");
    let first = SecretKey::generate();
    let try_join = |key: SecretKey, who: Headers| {
        let relay = relay.clone();
        async move {
            let join = challenged(&relay, who).await.unwrap();
            join.hello(NodeKind::Client, &key).await.map(drop)
        }
    };
    try_join(first.clone(), ada.clone()).await.unwrap();
    let joins = (1..LIMIT).map(|_| try_join(SecretKey::generate(), ada.clone()));
    for joined in futures_util::future::join_all(joins).await {
        joined.unwrap();
    }
    eventually("they all left", || counts(&relay) == (LIMIT, 0)).await;
    // Past the write that is due.
    tokio::time::sleep(Duration::from_millis(600)).await;
    let file = dir.path().join("relay.mesh.json");
    let written = || std::fs::metadata(&file).unwrap().modified().unwrap();
    let before = written();
    for _ in 0..5 {
        assert_eq!(
            try_join(SecretKey::generate(), ada.clone()).await,
            Err(closed(
                proto::CLOSE_RATE_LIMITED,
                "too many new mesh nodes: retry after 60 s"
            ))
        );
    }
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(written(), before, "a refused join writes nothing");
    assert_eq!(counts(&relay), (LIMIT, 0));
    // A node it already has, and another account, still get in.
    try_join(first, ada).await.unwrap();
    try_join(SecretKey::generate(), account(&issuer, "bob"))
        .await
        .unwrap();
}

#[tokio::test]
async fn clients_that_join_together_stay_within_the_unpaired_limit() {
    const LIMIT: usize = 1024;
    let issuer = FakeIssuer::new(ISSUER);
    let relay = Relay::new(config(&issuer));
    // All past the check at the door before any of them counts. Opened a few
    // at a time: each has ten seconds to say hello.
    let key = SecretKey::generate;
    let mut nodes = Vec::new();
    for _ in 0..LIMIT - 8 {
        nodes.push(join(&relay, Vec::new(), NodeKind::Client).await);
    }
    let mut held = Vec::new();
    for _ in 0..16 {
        held.push(challenged(&relay, Vec::new()).await.unwrap());
    }
    let mut refused = 0;
    for late in held {
        match late.hello(NodeKind::Client, &key()).await {
            Ok(node) => nodes.push(node),
            Err(end) => {
                assert_eq!(
                    end,
                    closed(AGAIN, "too many unpaired mesh clients; retry later")
                );
                refused += 1;
            }
        }
    }
    assert_eq!((nodes.len(), refused), (LIMIT, 8));
    assert_eq!(status(&relay).connected, LIMIT);
    let again = challenged(&relay, Vec::new()).await;
    assert_eq!(again.err(), Some(StatusCode::SERVICE_UNAVAILABLE));
}

#[tokio::test]
async fn a_join_that_settles_after_a_drain_began_is_turned_away() {
    let issuer = FakeIssuer::new(ISSUER);
    for at in POINTS {
        let relay = Relay::new(RelayConfig {
            drain: Duration::ZERO,
            ..config(&issuer)
        });
        let late = hold(&relay, machine(ID, FIRST), NodeKind::Machine, at).await;
        relay.drain().await;
        late.assert_refused(
            proto::CLOSE_RELAY_CHANGED,
            "the relay is restarting: reconnect",
        )
        .await;
        assert_eq!(status(&relay).connected, 0, "{at:?}");
    }
}
