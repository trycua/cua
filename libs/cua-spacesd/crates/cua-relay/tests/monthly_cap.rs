// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The monthly cap on relayed traffic (`cua_relay::egress`), end to end:
//! tunnels and the mesh relay spend one budget, clients hear why they are
//! refused, a restart does not reset it, the next month does, and the
//! binary refuses to run a cap it cannot keep.

use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, Instant};

use cua_mesh::proto::{self, ClientMsg, NodeKind, ServerMsg};
use cua_mesh::{PublicKey, SecretKey};
use cua_relay::clock::Clock;
use cua_relay::egress::{Class, Refusal, LIMIT_REACHED, MAX_CHUNK};
use cua_relay::mesh::MeshStatus;
use cua_relay::server::{Relay, RelayConfig};
use futures_util::{SinkExt as _, StreamExt as _};
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_util::sync::CancellationToken;

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const WAIT: Duration = Duration::from_secs(10);
const CAP: u64 = 64 << 20;
const TUNNEL_ID: &str = "tunnel-machine-01";
const MESH_ID: &str = "mesh-machine-01";

async fn serve_relay(
    relay: &Relay,
) -> (
    String,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let serving = relay.clone();
    let task = tokio::spawn(async move {
        let _ = serving
            .serve(listener, async move {
                let _ = stop_rx.await;
            })
            .await;
    });
    (base, stop_tx, task)
}

async fn connect_raw_node(
    base: &str,
    kind: NodeKind,
    key: &SecretKey,
    disco: &SecretKey,
    headers: &[(&str, &str)],
) -> WsStream {
    let pin = "0".repeat(64);
    match say_hello(base, kind, key, disco, headers, &pin, &[]).await {
        (ws, ServerMsg::Welcome { .. }) => ws,
        (_, other) => panic!("expected welcome, got {other:?}"),
    }
}

/// Connects as `key` with `quic_pin`, to be reached at `endpoints`, and
/// returns what the relay says to it.
async fn say_hello(
    base: &str,
    kind: NodeKind,
    key: &SecretKey,
    disco: &SecretKey,
    headers: &[(&str, &str)],
    quic_pin: &str,
    endpoints: &[SocketAddr],
) -> (WsStream, ServerMsg) {
    let url = format!(
        "{}{}",
        base.replace("http://", "ws://"),
        proto::CONNECT_PATH
    );
    let mut req = url.as_str().into_client_request().unwrap();
    for (k, v) in headers {
        req.headers_mut().insert(
            http::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            http::header::HeaderValue::from_str(v).unwrap(),
        );
    }
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    let (server_key, nonce) = match tokio::time::timeout(WAIT, ws.next()).await {
        Ok(Some(Ok(WsMessage::Text(t)))) => match serde_json::from_str::<ServerMsg>(&t).unwrap() {
            ServerMsg::Challenge {
                server_key, nonce, ..
            } => (server_key, nonce),
            other => panic!("expected challenge, got {other:?}"),
        },
        other => panic!("expected challenge frame, got {other:?}"),
    };
    let hello = ClientMsg::Hello {
        version: proto::VERSION,
        kind,
        node_key: key.public(),
        disco_key: disco.public(),
        quic_pin: quic_pin.into(),
        name: "node".into(),
        endpoints: endpoints.to_vec(),
        proof: proto::hello_proof(key, &server_key, &nonce),
        ephemeral: false,
    };
    ws.send(WsMessage::Text(serde_json::to_string(&hello).unwrap()))
        .await
        .unwrap();
    match tokio::time::timeout(WAIT, ws.next()).await {
        Ok(Some(Ok(WsMessage::Text(t)))) => (ws, serde_json::from_str(&t).unwrap()),
        other => panic!("expected an answer to the hello, got {other:?}"),
    }
}

/// Every peer gets a node's pin in its network map: it is a SHA-256 in hex,
/// as real nodes send, or the node is turned away.
#[tokio::test]
async fn a_pin_that_is_no_hash_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let relay = relay_at(dir.path(), &Clock::default());
    let (base, _stop, _task) = serve_relay(&relay).await;
    let hello = |pin: String| {
        let base = base.clone();
        async move {
            let (key, disco) = (SecretKey::generate(), SecretKey::generate());
            say_hello(&base, NodeKind::Client, &key, &disco, &[], &pin, &[])
                .await
                .1
        }
    };
    for bad in [
        String::new(),
        "0".repeat(63),
        "0".repeat(65),
        "g".repeat(64),
        "x".repeat(60_000),
    ] {
        match hello(bad).await {
            ServerMsg::Error { message } => assert!(message.contains("pin"), "{message}"),
            other => panic!("{other:?}"),
        }
    }
    let real = cua_mesh::NodeIdentity::generate().unwrap().cert_pin();
    let answer = hello(real).await;
    assert!(matches!(answer, ServerMsg::Welcome { .. }), "{answer:?}");
}

/// Pairs `client` with `machine` over their raw coordinator sockets and waits
/// until both have received netmaps containing each other.
async fn pair_and_wait_netmaps(
    machine_ws: &mut WsStream,
    machine_key: PublicKey,
    client_ws: &mut WsStream,
    client_key: PublicKey,
    machine_id: &str,
) {
    let ts = proto::now_secs();
    let pair = ClientMsg::Pair {
        machine_id: machine_id.into(),
        ts,
        proof: proto::pair_proof("env-secret", machine_id, &client_key, ts),
    };
    client_ws
        .send(WsMessage::Text(serde_json::to_string(&pair).unwrap()))
        .await
        .unwrap();

    // Machine accepts the pairing request.
    let request_id = loop {
        match tokio::time::timeout(WAIT, machine_ws.next()).await {
            Ok(Some(Ok(WsMessage::Text(t)))) => {
                match serde_json::from_str::<ServerMsg>(&t).unwrap() {
                    ServerMsg::PairRequest { request_id, .. } => break request_id,
                    ServerMsg::Netmap { .. } | ServerMsg::Pong => {}
                    other => panic!("unexpected machine msg while pairing: {other:?}"),
                }
            }
            other => panic!("expected pair request on machine, got {other:?}"),
        }
    };
    let reply = ClientMsg::PairReply {
        request_id,
        accept: true,
        reason: String::new(),
    };
    machine_ws
        .send(WsMessage::Text(serde_json::to_string(&reply).unwrap()))
        .await
        .unwrap();

    // Wait until client gets PairResult(ok=true) and a netmap naming machine_key.
    let mut paired = false;
    let mut client_has_peer = false;
    while !(paired && client_has_peer) {
        match tokio::time::timeout(WAIT, client_ws.next()).await {
            Ok(Some(Ok(WsMessage::Text(t)))) => {
                match serde_json::from_str::<ServerMsg>(&t).unwrap() {
                    ServerMsg::PairResult { ok, .. } => {
                        assert!(ok, "pairing failed");
                        paired = true;
                    }
                    ServerMsg::Netmap { peers } => {
                        if peers.iter().any(|p| p.node_key == machine_key) {
                            client_has_peer = true;
                        }
                    }
                    ServerMsg::Pong => {}
                    other => panic!("unexpected client msg while pairing: {other:?}"),
                }
            }
            other => panic!("expected pair result/netmap on client, got {other:?}"),
        }
    }

    // Wait until machine has a netmap naming client_key.
    loop {
        match tokio::time::timeout(WAIT, machine_ws.next()).await {
            Ok(Some(Ok(WsMessage::Text(t)))) => {
                match serde_json::from_str::<ServerMsg>(&t).unwrap() {
                    ServerMsg::Netmap { peers } => {
                        if peers.iter().any(|p| p.node_key == client_key) {
                            break;
                        }
                    }
                    ServerMsg::Pong => {}
                    other => panic!("unexpected machine msg awaiting netmap: {other:?}"),
                }
            }
            other => panic!("expected netmap on machine, got {other:?}"),
        }
    }
}

/// A node that changed its endpoints as often as it may does not get around
/// that by connecting again: its peers keep the last ones until its turn.
#[tokio::test]
async fn a_hello_is_held_to_the_endpoint_limit_too() {
    let dir = tempfile::tempdir().unwrap();
    let relay = relay_at(dir.path(), &Clock::default());
    let (base, _stop, _task) = serve_relay(&relay).await;
    let (machine, client) = (SecretKey::generate(), SecretKey::generate());
    let disco = SecretKey::generate();
    let headers = [
        ("authorization", "Bearer reg-token"),
        (proto::MACHINE_ID_HEADER, MESH_ID),
    ];
    let mut m_ws = connect_raw_node(&base, NodeKind::Machine, &machine, &disco, &headers).await;
    let other = SecretKey::generate();
    let mut c_ws = connect_raw_node(&base, NodeKind::Client, &client, &other, &[]).await;
    let (m, c) = (machine.public(), client.public());
    pair_and_wait_netmaps(&mut m_ws, m, &mut c_ws, c, MESH_ID).await;
    let at = |port: u16| SocketAddr::from(([203, 0, 113, 10], port));

    // The endpoints the client has of the machine, each time it is told.
    let mut told = async |wait: Duration, until: Option<SocketAddr>| {
        let deadline = tokio::time::Instant::now() + wait;
        let mut all = Vec::new();
        while let Ok(Some(Ok(m))) = tokio::time::timeout_at(deadline, c_ws.next()).await {
            let WsMessage::Text(t) = m else { continue };
            if let ServerMsg::Netmap { peers } = serde_json::from_str(&t).unwrap() {
                all.extend(peers.into_iter().flat_map(|p| p.endpoints));
            }
            if until.is_some_and(|last| all.last() == Some(&last)) {
                break;
            }
        }
        all
    };
    for port in 1..=20 {
        let endpoints = vec![at(port)];
        let change = serde_json::to_string(&ClientMsg::Endpoints { endpoints }).unwrap();
        m_ws.send(WsMessage::Text(change)).await.unwrap();
    }
    assert_eq!(told(WAIT, Some(at(20))).await.last(), Some(&at(20)));

    let pin = "0".repeat(64);
    let again = [at(1000)];
    let (_m_ws, answer) = say_hello(
        &base,
        NodeKind::Machine,
        &machine,
        &disco,
        &headers,
        &pin,
        &again,
    )
    .await;
    assert!(matches!(answer, ServerMsg::Welcome { .. }), "{answer:?}");
    let after = told(Duration::from_secs(3), None).await;
    assert!(!after.contains(&at(1000)), "{after:?}");
}

/// The next relayed packet, or the notice that there will be none.
async fn relayed_or_notice(ws: &mut WsStream) -> Result<Vec<u8>, String> {
    loop {
        match tokio::time::timeout(WAIT, ws.next()).await {
            Ok(Some(Ok(WsMessage::Binary(b)))) => {
                return Ok(proto::parse_frame(&b).expect("frame").2.to_vec())
            }
            Ok(Some(Ok(WsMessage::Text(t)))) => {
                if let ServerMsg::RelayUnavailable { code, .. } = serde_json::from_str(&t).unwrap()
                {
                    return Err(code);
                }
            }
            other => panic!("expected a packet or a notice, got {other:?}"),
        }
    }
}

async fn mesh_status(base: &str) -> MeshStatus {
    reqwest::Client::new()
        .get(format!("{base}/relay/v1/mesh"))
        .bearer_auth("admin")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

/// A request for `/held` arrived, and may be answered.
static ARRIVED: Notify = Notify::const_new();
static ANSWER: Notify = Notify::const_new();

/// `/endless` streams without end, `/held` answers when [`ANSWER`] says so;
/// anything else answers `ok`.
async fn local_http_machine() -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let endless = || async {
        let chunk = bytes::Bytes::from(vec![7u8; 64 * 1024]);
        axum::body::Body::from_stream(futures_util::stream::repeat_with(move || {
            Ok::<_, std::io::Error>(chunk.clone())
        }))
    };
    let app = axum::Router::new()
        .route("/endless", axum::routing::get(endless))
        .route(
            "/held",
            axum::routing::any(|| async {
                ARRIVED.notify_one();
                ANSWER.notified().await;
                "held"
            }),
        )
        .fallback(|| async { "ok" });
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    addr
}

async fn join_tunnel(relay: &Relay, base: &str) -> CancellationToken {
    let stop = CancellationToken::new();
    let mut join = cua_relay::client::JoinConfig::new(
        base.replace("http://", "ws://"),
        "reg-token".into(),
        TUNNEL_ID.into(),
        local_http_machine().await,
    );
    join.heartbeat = Duration::from_secs(1);
    tokio::spawn(cua_relay::client::run(join, stop.clone()));
    let deadline = Instant::now() + WAIT;
    while !relay.machine_ids().iter().any(|m| m == TUNNEL_ID) {
        assert!(Instant::now() < deadline, "the computer never joined");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    stop
}

fn relay_at(dir: &Path, clock: &Clock) -> Relay {
    Relay::new(RelayConfig {
        tokens: vec!["reg-token".into()],
        admin_token: Some("admin".into()),
        require_client_credentials: false,
        state_file: Some(dir.join("relay.json")),
        monthly_cap_bytes: CAP,
        egress_clock: clock.clone(),
        ..RelayConfig::default()
    })
}

async fn refused(base: &str) -> reqwest::Response {
    let r = reqwest::get(format!("{base}/m/{TUNNEL_ID}/"))
        .await
        .unwrap();
    assert_eq!(r.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.headers()["x-cua-relay-error"], LIMIT_REACHED);
    r
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tunnels_and_the_mesh_share_one_cap_that_outlives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Clock::default();
    let relay = relay_at(dir.path(), &clock);
    let (base, stop, task) = serve_relay(&relay).await;
    let tunnel = join_tunnel(&relay, &base).await;

    let (machine, client) = (SecretKey::generate(), SecretKey::generate());
    let mut m_ws = connect_raw_node(
        &base,
        NodeKind::Machine,
        &machine,
        &SecretKey::generate(),
        &[
            ("authorization", "Bearer reg-token"),
            (proto::MACHINE_ID_HEADER, MESH_ID),
        ],
    )
    .await;
    let mut c_ws = connect_raw_node(
        &base,
        NodeKind::Client,
        &client,
        &SecretKey::generate(),
        &[],
    )
    .await;
    pair_and_wait_netmaps(
        &mut m_ws,
        machine.public(),
        &mut c_ws,
        client.public(),
        MESH_ID,
    )
    .await;
    let packet = vec![4u8; 1000];
    let frame = proto::frame(proto::FRAME_SEND, &machine.public(), &packet);

    // Both paths work and count.
    let paired = mesh_status(&base).await.monthly_relayed_bytes;
    c_ws.send(WsMessage::Binary(frame.clone())).await.unwrap();
    assert_eq!(relayed_or_notice(&mut m_ws).await, Ok(packet.clone()));
    let meshed = mesh_status(&base).await.monthly_relayed_bytes;
    assert!(meshed >= paired + 1000);
    let r = reqwest::get(format!("{base}/m/{TUNNEL_ID}/"))
        .await
        .unwrap();
    assert_eq!(r.text().await.unwrap(), "ok");
    assert!(mesh_status(&base).await.monthly_relayed_bytes > meshed);

    // A download through the tunnel is cut when the cap is used up.
    let mut download = reqwest::get(format!("{base}/m/{TUNNEL_ID}/endless"))
        .await
        .unwrap();
    let mut got = 0u64;
    let cut = loop {
        match tokio::time::timeout(WAIT, download.chunk()).await {
            Ok(Ok(Some(chunk))) => got += chunk.len() as u64,
            Ok(Ok(None)) => break false,
            Ok(Err(_)) => break true,
            Err(_) => panic!("the download hangs after {got} bytes"),
        }
        assert!(got <= CAP, "{got} bytes passed the cap");
    };
    assert!(cut, "a download cut short must not look complete");
    assert!(got > CAP / 2, "only {got} bytes");
    let s = mesh_status(&base).await;
    assert!(s.monthly_cap_reached);
    assert!(s.monthly_relayed_bytes <= CAP);

    // New requests are told why, and the mesh relay is closed by the same cap.
    let r = refused(&base).await;
    let wait: u64 = r.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=31 * 86_400).contains(&wait), "{wait}");
    let body = r.text().await.unwrap();
    assert!(body.contains("relay monthly limit reached"), "{body}");
    let r = reqwest::Client::new()
        .post(format!("{base}/m/{TUNNEL_ID}/cua.env.v1.X/Y"))
        .header("content-type", "application/grpc")
        .header("authorization", "Bearer t")
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers()["grpc-status"], "8");
    assert_eq!(r.headers()["x-cua-relay-error"], LIMIT_REACHED);
    c_ws.send(WsMessage::Binary(frame.clone())).await.unwrap();
    assert_eq!(
        relayed_or_notice(&mut c_ws).await,
        Err(LIMIT_REACHED.to_owned())
    );
    // The relay itself, and both registrations, stay up.
    assert!(reqwest::get(format!("{base}/v1/info"))
        .await
        .unwrap()
        .status()
        .is_success());
    assert!(relay.machine_ids().iter().any(|m| m == TUNNEL_ID));
    let metrics = reqwest::get(format!("{base}/metrics"))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    for line in [
        "cua_relay_egress_cap_reached 1".to_owned(),
        format!("cua_relay_egress_month_cap_bytes {CAP}"),
        "cua_relay_state_store_ok{store=\"egress\"} 1".to_owned(),
    ] {
        assert!(metrics.contains(&line), "{line} missing from:\n{metrics}");
    }

    tunnel.cancel();
    drop((m_ws, c_ws));
    let _ = stop.send(());
    tokio::time::timeout(2 * WAIT, task).await.unwrap().unwrap();
    let used = relay.budget().snapshot().used_bytes;
    drop(relay);

    // A restart changes nothing; a node that connects hears it unasked.
    let relay = relay_at(dir.path(), &clock);
    assert_eq!(relay.budget().snapshot().used_bytes, used);
    let (base, stop, task) = serve_relay(&relay).await;
    let tunnel = join_tunnel(&relay, &base).await;
    refused(&base).await;
    let mut ws = connect_raw_node(
        &base,
        NodeKind::Client,
        &client,
        &SecretKey::generate(),
        &[],
    )
    .await;
    assert_eq!(
        relayed_or_notice(&mut ws).await,
        Err(LIMIT_REACHED.to_owned())
    );

    // The next month does.
    clock.advance(Duration::from_secs(32 * 86_400));
    let r = reqwest::get(format!("{base}/m/{TUNNEL_ID}/"))
        .await
        .unwrap();
    assert_eq!(r.text().await.unwrap(), "ok");
    assert!(!mesh_status(&base).await.monthly_cap_reached);
    tunnel.cancel();
    let _ = stop.send(());
    tokio::time::timeout(2 * WAIT, task).await.unwrap().unwrap();
}

/// The budget runs out while a computer works on a request: the client hears
/// that, over HTTP/1 and gRPC, and not that the computer failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_the_cap_ends_before_its_answer_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let relay = relay_at(dir.path(), &Clock::default());
    let (base, _stop, _task) = serve_relay(&relay).await;
    let _tunnel = join_tunnel(&relay, &base).await;

    for grpc in [false, true] {
        let url = format!("{base}/m/{TUNNEL_ID}/held");
        let asked = tokio::spawn(async move {
            if grpc {
                return grpc_call(&url).await;
            }
            let r = reqwest::get(url).await.unwrap();
            (r.status(), r.headers().clone())
        });
        tokio::time::timeout(WAIT, ARRIVED.notified())
            .await
            .expect("the request reached the computer");
        // Everything else the relay forwards uses the month up.
        let mut spent = Vec::new();
        loop {
            match relay.budget().reserve(Class::Data, MAX_CHUNK) {
                Ok(r) => spent.push(r),
                Err(Refusal::Claiming) => tokio::time::sleep(Duration::from_millis(5)).await,
                Err(refusal) => {
                    assert_eq!(refusal.code(), LIMIT_REACHED);
                    break;
                }
            }
        }
        ANSWER.notify_one();
        let (status, headers) = tokio::time::timeout(WAIT, asked).await.unwrap().unwrap();
        if grpc {
            assert_eq!(headers["grpc-status"], "8");
        } else {
            assert_eq!(status, reqwest::StatusCode::SERVICE_UNAVAILABLE);
        }
        assert_eq!(headers["x-cua-relay-error"], LIMIT_REACHED);
        assert!(headers.contains_key("retry-after"));
        for r in spent {
            relay.budget().settle(r, 0);
        }
    }
}

/// An HTTP/2 call, as gRPC clients make it: the status and headers.
async fn grpc_call(url: &str) -> (reqwest::StatusCode, http::HeaderMap) {
    let uri: http::Uri = url.parse().unwrap();
    let tcp = tokio::net::TcpStream::connect(uri.authority().unwrap().as_str())
        .await
        .unwrap();
    let (mut sender, conn) = hyper::client::conn::http2::handshake(
        hyper_util::rt::TokioExecutor::new(),
        hyper_util::rt::TokioIo::new(tcp),
    )
    .await
    .unwrap();
    tokio::spawn(conn);
    let request = http::Request::post(uri)
        .header("content-type", "application/grpc")
        .header("authorization", "Bearer t")
        .body(axum::body::Body::empty())
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    (response.status(), response.headers().clone())
}

#[cfg(unix)]
mod binary {
    use std::process::{Child, Command, Stdio};

    use cua_relay::clock::period_of;

    use super::*;

    struct Spawned(Child);

    impl Drop for Spawned {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// The relay in `dir`, with `env` and none of this shell's own settings.
    fn spawn(dir: &Path, port: u16, env: &[(&str, &str)]) -> Spawned {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cua-relay"));
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("CUA_RELAY_") {
                cmd.env_remove(name);
            }
        }
        cmd.current_dir(dir)
            .env("CUA_RELAY_LISTEN", format!("127.0.0.1:{port}"))
            .env("CUA_RELAY_TOKENS", "bin-cap-token")
            .env("CUA_RELAY_ADMIN_TOKEN", "admin")
            .envs(env.iter().copied())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Spawned(cmd.spawn().expect("spawn cua-relay"))
    }

    /// A relay that answers. A port that was free a moment ago may be taken
    /// by now, so a relay that exits is tried again on another.
    async fn start(dir: &Path, env: &[(&str, &str)]) -> (Spawned, String) {
        for _ in 0..5 {
            let port = free_port();
            let mut relay = spawn(dir, port, env);
            let base = format!("http://127.0.0.1:{port}");
            let deadline = Instant::now() + Duration::from_secs(20);
            while relay.0.try_wait().unwrap().is_none() {
                if let Ok(r) = reqwest::get(format!("{base}/v1/info")).await {
                    if r.status().is_success() {
                        return (relay, base);
                    }
                }
                assert!(Instant::now() < deadline, "the relay does not answer");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        panic!("the relay did not start on any of 5 ports");
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    async fn refuses_to_start(dir: &Path, env: &[(&str, &str)]) {
        let mut relay = spawn(dir, free_port(), env);
        let deadline = Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(status) = relay.0.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "started with {env:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert!(!status.success(), "{env:?}");
    }

    const CAP_VAR: &str = "CUA_RELAY_MONTHLY_CAP_BYTES";
    const FILE_VAR: &str = "CUA_RELAY_EGRESS_FILE";

    #[tokio::test]
    async fn the_cap_and_its_file_come_from_the_environment() {
        let dir = tempfile::tempdir().unwrap();
        let month = period_of(cua_relay::assertion::now_secs());
        std::fs::write(
            dir.path().join("count.json"),
            format!(r#"{{"period":"{month}","relayed_bytes":42000}}"#),
        )
        .unwrap();
        // A bare file name: next to where the relay runs.
        let env = [(CAP_VAR, "500000000000"), (FILE_VAR, "count.json")];
        let (_relay, base) = start(dir.path(), &env).await;
        let s = mesh_status(&base).await;
        assert_eq!(s.monthly_period, month);
        assert_eq!(s.monthly_relayed_bytes, 42_000);
        assert_eq!(s.monthly_cap_bytes, 500_000_000_000);
        assert!(!s.monthly_cap_reached);

        // A second relay on the same count waits for the first one to go.
        let port = free_port();
        let mut second = spawn(dir.path(), port, &env);
        let answered = tokio::time::timeout(
            Duration::from_secs(2),
            reqwest::get(format!("http://127.0.0.1:{port}/v1/info")),
        )
        .await;
        assert!(!matches!(answered, Ok(Ok(_))), "two relays on one count");
        assert!(second.0.try_wait().unwrap().is_none(), "it gave up");
        drop(second);
    }

    /// A deploy that adds a cap it cannot keep exits while the relay it was
    /// to replace still owns the state, instead of waiting to take over.
    #[tokio::test]
    async fn a_bad_cap_is_refused_before_waiting_for_the_running_relay() {
        let dir = tempfile::tempdir().unwrap();
        let devices = ("CUA_RELAY_DEVICES_FILE", "devices.json");
        let (mut running, base) = start(dir.path(), &[devices]).await;
        // Nowhere to keep the count, and a count it cannot read.
        refuses_to_start(dir.path(), &[devices, (CAP_VAR, "1000000000")]).await;
        std::fs::write(dir.path().join("bad.json"), "{").unwrap();
        refuses_to_start(
            dir.path(),
            &[devices, (CAP_VAR, "1000000000"), (FILE_VAR, "bad.json")],
        )
        .await;
        std::fs::create_dir(dir.path().join("counts")).unwrap();
        // Nothing, a directory and one that does not exist yet are no file to
        // keep it in, with a cap or without one.
        for (cap, file) in [
            ("1000000000", ""),
            ("0", ""),
            ("0", "."),
            ("1000000000", "new/"),
            ("0", "new/"),
            ("1000000000", "new/."),
            ("0", "new/."),
            ("0", "counts"),
        ] {
            refuses_to_start(dir.path(), &[devices, (CAP_VAR, cap), (FILE_VAR, file)]).await;
        }
        assert!(running.0.try_wait().unwrap().is_none());
        let r = reqwest::get(format!("{base}/v1/info")).await.unwrap();
        assert!(r.status().is_success());
    }

    #[tokio::test]
    async fn without_a_cap_nothing_is_needed_and_nothing_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        for env in [&[][..], &[(CAP_VAR, "0")][..]] {
            let (_relay, base) = start(dir.path(), env).await;
            let s = mesh_status(&base).await;
            assert_eq!((s.monthly_cap_bytes, s.monthly_cap_reached), (0, false));
        }
    }

    #[tokio::test]
    async fn a_cap_it_cannot_keep_is_a_startup_error() {
        let dir = tempfile::tempdir().unwrap();
        for bad in ["", "-1", "5GB", "1.5"] {
            refuses_to_start(dir.path(), &[(CAP_VAR, bad), (FILE_VAR, "c.json")]).await;
        }
        // Nowhere to keep the count.
        refuses_to_start(dir.path(), &[(CAP_VAR, "1000000000")]).await;
        // A count it cannot read.
        std::fs::write(dir.path().join("bad.json"), "{").unwrap();
        refuses_to_start(
            dir.path(),
            &[(CAP_VAR, "1000000000"), (FILE_VAR, "bad.json")],
        )
        .await;
    }
}
