// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Two real nodes (UDP sockets, WireGuard, QUIC) and an in-process
//! coordinator: streams, direct and relayed paths, pairing, UDP
//! forwarding, and outages (coordinator crash, relay loss, NAT rebinding).

use std::sync::Arc;
use std::time::Duration;

use cua_mesh::testing::FakeCoordinator;
use cua_mesh::{Error, Mesh, MeshConfig, Mode, NodeKind, Path, PublicKey, static_auth};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const READY: Duration = Duration::from_secs(10);
/// Tests that restart the coordinator must not wait out the production
/// reconnect pacing (a jittered 1s plus up to 10s of spread after a relay
/// drop), which can exceed `READY` on a slow runner.
const FAST_RECONNECT: u32 = 20;

async fn node(
    coord: &FakeCoordinator,
    kind: NodeKind,
    dir: &std::path::Path,
    name: &str,
    relay_only: bool,
) -> Mesh {
    node_on_media_port(coord, kind, dir, name, relay_only, cua_mesh::MEDIA_UDP_PORT).await
}

async fn node_on_media_port(
    coord: &FakeCoordinator,
    kind: NodeKind,
    dir: &std::path::Path,
    name: &str,
    relay_only: bool,
    media_udp_port: u16,
) -> Mesh {
    let mut headers = Vec::new();
    if kind == NodeKind::Machine {
        headers.push(("x-cua-machine-id".to_owned(), format!("machine-{name}")));
    }
    let mut cfg = MeshConfig::new(
        coord.url.clone(),
        kind,
        Some(dir.join(format!("{name}.json"))),
        static_auth(headers),
    );
    cfg.name = name.to_owned();
    cfg.stun = vec![coord.stun.to_string()];
    cfg.relay_only = relay_only;
    cfg.media_udp_port = media_udp_port;
    cfg.reconnect_speedup = FAST_RECONNECT;
    cfg.approved_path = Some(dir.join(format!("{name}-approved.json")));
    let m = Mesh::start(cfg).await.expect("start");
    m.wait_ready(READY).await.expect("ready");
    m
}

/// Serves `echo` streams on a machine: every byte comes back.
fn serve_echo(machine: &Mesh) {
    let m = machine.clone();
    tokio::spawn(async move {
        while let Some(incoming) = m.accept().await {
            assert_eq!(incoming.header.service, "echo");
            tokio::spawn(async move {
                let (mut r, mut w) = tokio::io::split(incoming.stream);
                let _ = tokio::io::copy(&mut r, &mut w).await;
                let _ = w.shutdown().await;
            });
        }
    });
}

async fn wait_peer(m: &Mesh, key: &PublicKey) {
    for _ in 0..100 {
        if m.peers().iter().any(|p| &p.node_key == key) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("peer never appeared");
}

async fn wait_path(m: &Mesh, key: &PublicKey, want_direct: bool, within: Duration) -> Path {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let p = m.path(key).expect("peer");
        if matches!(p, Path::Direct(_)) == want_direct {
            return p;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "path stayed {p} (wanted direct={want_direct})"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn roundtrip(stream: &mut cua_mesh::MeshStream, n: usize) {
    let data: Vec<u8> = (0..n).map(|i| (i * 7) as u8).collect();
    let (mut r, mut w) = tokio::io::split(stream);
    let writer = async {
        w.write_all(&data).await.unwrap();
        w.flush().await.unwrap();
    };
    let mut got = vec![0u8; n];
    let reader = async { r.read_exact(&mut got).await.unwrap() };
    tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(writer, reader)
    })
    .await
    .expect("roundtrip timed out");
    assert_eq!(got, data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn streams_go_direct_and_carry_data() {
    let dir = tempfile::tempdir().unwrap();
    let coord = FakeCoordinator::start(Mode::Account).await;
    let machine = node(&coord, NodeKind::Machine, dir.path(), "m", false).await;
    let client = node(&coord, NodeKind::Client, dir.path(), "c", false).await;
    serve_echo(&machine);
    wait_peer(&client, &machine.node_key()).await;
    let info = client.machine("machine-m").expect("machine in the map");
    assert_eq!(info.addr(), machine.addr());

    let mut s = client
        .open_stream(&machine.node_key(), "echo", None)
        .await
        .unwrap();
    roundtrip(&mut s, 64 * 1024).await;
    // Discovery moves it off the relay.
    wait_path(&client, &machine.node_key(), true, Duration::from_secs(10)).await;
    wait_path(&machine, &client.node_key(), true, Duration::from_secs(10)).await;
    roundtrip(&mut s, 4 << 20).await;
    let st = client.status();
    let peer = st
        .peers
        .iter()
        .find(|p| p.node_key == machine.node_key())
        .unwrap();
    assert!(peer.tx_direct > 4 << 20, "{peer:?}");
    // The machine sees who the client is.
    let seen = machine
        .peers()
        .into_iter()
        .find(|p| p.node_key == client.node_key())
        .unwrap();
    assert_eq!(seen.grant.unwrap().account, "acct-1");
}

/// A node whose network refuses the local network (`lan = false`) still
/// carries streams, and none of its paths is a local-network one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_without_the_local_network_still_carries_streams() {
    let dir = tempfile::tempdir().unwrap();
    let coord = FakeCoordinator::start(Mode::Account).await;
    let start = |kind: NodeKind, name: &'static str| {
        let coord = &coord;
        let dir = dir.path().to_path_buf();
        async move {
            let mut headers = Vec::new();
            if kind == NodeKind::Machine {
                headers.push(("x-cua-machine-id".to_owned(), format!("machine-{name}")));
            }
            let mut cfg = MeshConfig::new(
                coord.url.clone(),
                kind,
                Some(dir.join(format!("{name}.json"))),
                static_auth(headers),
            );
            cfg.name = name.to_owned();
            cfg.stun = vec![coord.stun.to_string()];
            cfg.lan = false;
            cfg.reconnect_speedup = FAST_RECONNECT;
            cfg.approved_path = Some(dir.join(format!("{name}-approved.json")));
            let m = Mesh::start(cfg).await.expect("start");
            m.wait_ready(READY).await.expect("ready");
            m
        }
    };
    let machine = start(NodeKind::Machine, "m").await;
    let client = start(NodeKind::Client, "c").await;
    serve_echo(&machine);
    wait_peer(&client, &machine.node_key()).await;
    let mut s = client
        .open_stream(&machine.node_key(), "echo", None)
        .await
        .unwrap();
    roundtrip(&mut s, 256 * 1024).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    for m in [&machine, &client] {
        for p in m.status().peers {
            assert_ne!(p.path_kind, "lan", "{p:?}");
        }
    }
}

/// The local addresses of a node that may not use the local network are not
/// told to anyone: not when it starts that way, nor from the moment it is
/// set.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_without_the_local_network_does_not_advertise_its_local_addresses() {
    // A STUN server on the local network, so the nodes have a local address
    // on any computer.
    let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let lan_stun = sock.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        loop {
            let (n, from) = sock.recv_from(&mut buf).await.unwrap();
            if let Some(tx) = cua_mesh::stun::parse_request(&buf[..n]) {
                let local = "192.168.77.7:4500".parse().unwrap();
                let reply = cua_mesh::stun::response(tx, local);
                sock.send_to(&reply, from).await.unwrap();
            }
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let coord = FakeCoordinator::start(Mode::Account).await;
    let watcher = node(&coord, NodeKind::Client, dir.path(), "w", false).await;
    let machine = async |name: &str, lan: bool| {
        let id = ("x-cua-machine-id".to_owned(), format!("machine-{name}"));
        let mut cfg = MeshConfig::new(
            coord.url.clone(),
            NodeKind::Machine,
            Some(dir.path().join(format!("{name}.json"))),
            static_auth(vec![id]),
        );
        cfg.stun = vec![coord.stun.to_string(), lan_stun.to_string()];
        cfg.lan = lan;
        cfg.approved_path = Some(dir.path().join(format!("{name}-approved.json")));
        let m = Mesh::start(cfg).await.expect("start");
        m.wait_ready(READY).await.expect("ready");
        m
    };
    let local = |eps: &[std::net::SocketAddr]| eps.iter().any(cua_mesh::engine::is_lan);
    let told = |m: &Mesh| {
        let peers = watcher.peers();
        let peer = peers.iter().find(|p| p.node_key == m.node_key());
        peer.map(|p| p.endpoints.clone()).unwrap_or_default()
    };
    let hears = async |m: &Mesh, want_local: bool| {
        for _ in 0..100 {
            let eps = told(m);
            if !eps.is_empty() && local(&eps) == want_local {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("wanted local={want_local}, told {:?}", told(m));
    };

    let shut = machine("shut", false).await;
    hears(&shut, false).await;
    assert!(!local(&shut.status().endpoints));

    let open = machine("open", true).await;
    hears(&open, true).await;
    open.set_lan(false);
    assert!(!local(&open.status().endpoints));
    hears(&open, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_relay_carries_only_ciphertext_when_direct_fails() {
    let dir = tempfile::tempdir().unwrap();
    let coord = FakeCoordinator::start(Mode::Account).await;
    let machine = node(&coord, NodeKind::Machine, dir.path(), "m", true).await;
    let client = node(&coord, NodeKind::Client, dir.path(), "c", true).await;
    serve_echo(&machine);
    wait_peer(&client, &machine.node_key()).await;
    let mut s = client
        .open_stream(&machine.node_key(), "echo", None)
        .await
        .unwrap();
    let marker = b"PLAINTEXT-MARKER-0123456789".repeat(1000);
    let (mut r, mut w) = tokio::io::split(&mut s);
    w.write_all(&marker).await.unwrap();
    let mut got = vec![0u8; marker.len()];
    tokio::time::timeout(Duration::from_secs(20), r.read_exact(&mut got))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got, marker);
    assert_eq!(client.path(&machine.node_key()), Some(Path::Relay));
    assert!(coord.relayed_bytes() > marker.len() as u64);
    // The relay carried every byte, and never a byte of plaintext.
    assert!(!coord.relayed_contains(b"PLAINTEXT-MARKER"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_sessions_survive_a_coordinator_crash() {
    let dir = tempfile::tempdir().unwrap();
    let coord = FakeCoordinator::start(Mode::Account).await;
    let machine = node(&coord, NodeKind::Machine, dir.path(), "m", false).await;
    let client = node(&coord, NodeKind::Client, dir.path(), "c", false).await;
    serve_echo(&machine);
    wait_peer(&client, &machine.node_key()).await;
    let mut s = client
        .open_stream(&machine.node_key(), "echo", None)
        .await
        .unwrap();
    roundtrip(&mut s, 1024).await;
    wait_path(&client, &machine.node_key(), true, Duration::from_secs(10)).await;

    coord.stop();
    // The open stream keeps working, and new streams open, all direct.
    for _ in 0..5 {
        roundtrip(&mut s, 256 * 1024).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let mut s2 = client
        .open_stream(&machine.node_key(), "echo", None)
        .await
        .unwrap();
    roundtrip(&mut s2, 1024).await;
    assert!(!client.control_state().connected);

    coord.restart().await;
    client.wait_ready(READY).await.unwrap();
    roundtrip(&mut s, 1024).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relayed_sessions_resume_after_a_relay_restart() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
    let dir = tempfile::tempdir().unwrap();
    let coord = FakeCoordinator::start(Mode::Account).await;
    let machine = node(&coord, NodeKind::Machine, dir.path(), "m", true).await;
    let client = node(&coord, NodeKind::Client, dir.path(), "c", true).await;
    serve_echo(&machine);
    wait_peer(&client, &machine.node_key()).await;
    let mut s = client
        .open_stream(&machine.node_key(), "echo", None)
        .await
        .unwrap();
    roundtrip(&mut s, 1024).await;

    coord.stop();
    tokio::time::sleep(Duration::from_secs(3)).await;
    // Written while the relay is gone: QUIC retransmits once it is back.
    let pending = tokio::spawn(async move {
        roundtrip(&mut s, 64 * 1024).await;
        s
    });
    tokio::time::sleep(Duration::from_secs(2)).await;
    coord.restart().await;
    let mut s = tokio::time::timeout(Duration::from_secs(40), pending)
        .await
        .expect("stream resumed")
        .unwrap();
    roundtrip(&mut s, 1024).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_nat_rebinding_falls_back_and_finds_a_new_direct_path() {
    let dir = tempfile::tempdir().unwrap();
    let coord = FakeCoordinator::start(Mode::Account).await;
    let machine = node(&coord, NodeKind::Machine, dir.path(), "m", false).await;
    let client = node(&coord, NodeKind::Client, dir.path(), "c", false).await;
    serve_echo(&machine);
    wait_peer(&client, &machine.node_key()).await;
    let mut s = client
        .open_stream(&machine.node_key(), "echo", None)
        .await
        .unwrap();
    roundtrip(&mut s, 1024).await;
    wait_path(&client, &machine.node_key(), true, Duration::from_secs(10)).await;

    // The client moves to new ports, as after a network change.
    client.rebind().await.unwrap();
    roundtrip(&mut s, 128 * 1024).await;
    // The machine's direct path lands on one of the client's new ports. The
    // IPv4 and IPv6 sockets can get different ports (Windows hands the IPv6
    // one the next free port), and the machine's old path stays trusted for
    // a moment, so poll for any new port rather than the first endpoint's.
    let ports: Vec<u16> = client.status().endpoints.iter().map(|e| e.port()).collect();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let p = machine.path(&client.node_key()).expect("peer");
        if matches!(p, Path::Direct(a) if ports.contains(&a.port())) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the machine follows the client's new ports {ports:?}: path stayed {p}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    roundtrip(&mut s, 128 * 1024).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn static_mode_pairs_by_proof_only() {
    let dir = tempfile::tempdir().unwrap();
    let coord = FakeCoordinator::start(Mode::Static).await;
    let mut cfg = MeshConfig::new(
        coord.url.clone(),
        NodeKind::Machine,
        Some(dir.path().join("m.json")),
        static_auth(vec![("x-cua-machine-id".into(), "machine-m".into())]),
    );
    cfg.approved_path = Some(dir.path().join("approved.json"));
    cfg.pair_verifier = Some(Arc::new(|client, ts, proof| {
        cua_mesh::proto::verify_pair_proof(
            "the-env-token",
            "machine-m",
            client,
            ts,
            proof,
            cua_mesh::proto::now_secs(),
        )
    }));
    let machine = Mesh::start(cfg).await.unwrap();
    machine.wait_ready(READY).await.unwrap();
    serve_echo(&machine);
    let client = node(&coord, NodeKind::Client, dir.path(), "c", false).await;
    assert!(client.machine("machine-m").is_none(), "unpaired: no peers");

    let wrong = client.pair("machine-m", "not-the-token").await;
    assert!(matches!(wrong, Err(Error::Refused(_))), "{wrong:?}");
    assert!(client.machine("machine-m").is_none());

    client.pair("machine-m", "the-env-token").await.unwrap();
    let info = client
        .wait_machine("machine-m", Duration::from_secs(5))
        .await
        .expect("paired machine in the map");
    let mut s = client
        .open_stream(&info.node_key, "echo", None)
        .await
        .unwrap();
    roundtrip(&mut s, 32 * 1024).await;
    // The approval persisted on the machine.
    let saved = std::fs::read_to_string(dir.path().join("approved.json")).unwrap();
    assert!(saved.contains(&client.node_key().to_base64()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn loopback_forwards_carry_tcp_and_udp() {
    let dir = tempfile::tempdir().unwrap();
    let coord = FakeCoordinator::start(Mode::Account).await;
    let machine = node(&coord, NodeKind::Machine, dir.path(), "m", false).await;
    let client = node(&coord, NodeKind::Client, dir.path(), "c", false).await;
    serve_echo(&machine);
    // A local UDP echo service on the machine, served on the media port.
    let udp_echo = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let echo_addr = udp_echo.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        loop {
            let (n, src) = udp_echo.recv_from(&mut buf).await.unwrap();
            udp_echo.send_to(&buf[..n], src).await.unwrap();
        }
    });
    machine
        .serve_udp(cua_mesh::MEDIA_UDP_PORT, echo_addr)
        .unwrap();
    wait_peer(&client, &machine.node_key()).await;

    let fwd = client
        .forward(machine.node_key(), "echo", None)
        .await
        .unwrap();
    let mut tcp = tokio::net::TcpStream::connect(fwd.local).await.unwrap();
    tcp.write_all(b"hello over tcp").await.unwrap();
    let mut got = [0u8; 14];
    tcp.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"hello over tcp");

    let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut ok = false;
    for _ in 0..20 {
        udp.send_to(b"hello over udp", fwd.local).await.unwrap();
        let mut buf = [0u8; 64];
        if let Ok(Ok((n, _))) =
            tokio::time::timeout(Duration::from_millis(500), udp.recv_from(&mut buf)).await
        {
            assert_eq!(&buf[..n], b"hello over udp");
            ok = true;
            break;
        }
    }
    assert!(ok, "udp echo over the mesh");
}

/// Whether a datagram sent to the forward's UDP side comes back echoed
/// within `tries` half-seconds.
async fn udp_echoes(to: std::net::SocketAddr, tries: usize) -> bool {
    let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    for _ in 0..tries {
        udp.send_to(b"media", to).await.unwrap();
        let mut buf = [0u8; 64];
        if let Ok(Ok((n, _))) =
            tokio::time::timeout(Duration::from_millis(500), udp.recv_from(&mut buf)).await
        {
            assert_eq!(&buf[..n], b"media");
            return true;
        }
    }
    false
}

/// A machine that serves its media on another mesh UDP port (a Cua Spaces
/// Local host) is reached by a client that dials that port, and by no one
/// that dials the default.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_media_udp_port_is_configurable() {
    const LOCAL_PORT: u16 = 3222;
    let dir = tempfile::tempdir().unwrap();
    let coord = FakeCoordinator::start(Mode::Account).await;
    let machine = node_on_media_port(
        &coord,
        NodeKind::Machine,
        dir.path(),
        "m",
        false,
        LOCAL_PORT,
    )
    .await;
    assert_eq!(machine.media_udp_port(), LOCAL_PORT);
    let default_client = node(&coord, NodeKind::Client, dir.path(), "d", false).await;
    assert_eq!(default_client.media_udp_port(), cua_mesh::MEDIA_UDP_PORT);
    let local_client =
        node_on_media_port(&coord, NodeKind::Client, dir.path(), "l", false, LOCAL_PORT).await;
    serve_echo(&machine);
    let udp_echo = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let echo_addr = udp_echo.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        loop {
            let (n, src) = udp_echo.recv_from(&mut buf).await.unwrap();
            udp_echo.send_to(&buf[..n], src).await.unwrap();
        }
    });
    machine.serve_udp(LOCAL_PORT, echo_addr).unwrap();
    wait_peer(&local_client, &machine.node_key()).await;
    wait_peer(&default_client, &machine.node_key()).await;

    let to_local = local_client
        .forward(machine.node_key(), "echo", None)
        .await
        .unwrap();
    assert!(
        udp_echoes(to_local.local, 20).await,
        "a client on the host's port reaches its media"
    );
    let to_default = default_client
        .forward(machine.node_key(), "echo", None)
        .await
        .unwrap();
    assert!(
        !udp_echoes(to_default.local, 4).await,
        "a client on the default port does not"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removed_peers_are_cut() {
    let dir = tempfile::tempdir().unwrap();
    let coord = FakeCoordinator::start(Mode::Static).await;
    let mut cfg = MeshConfig::new(
        coord.url.clone(),
        NodeKind::Machine,
        Some(dir.path().join("m.json")),
        static_auth(vec![("x-cua-machine-id".into(), "machine-m".into())]),
    );
    cfg.approved_path = Some(dir.path().join("approved.json"));
    cfg.pair_verifier = Some(Arc::new(|_, _, _| true));
    cfg.reconnect_speedup = FAST_RECONNECT;
    let machine = Mesh::start(cfg).await.unwrap();
    machine.wait_ready(READY).await.unwrap();
    serve_echo(&machine);
    let client = node(&coord, NodeKind::Client, dir.path(), "c", false).await;
    client.pair("machine-m", "x").await.unwrap();
    let info = client
        .wait_machine("machine-m", Duration::from_secs(5))
        .await
        .unwrap();
    let mut s = client
        .open_stream(&info.node_key, "echo", None)
        .await
        .unwrap();
    roundtrip(&mut s, 1024).await;
    // The machine revokes the client; the next map drops it and its
    // connection ends.
    assert!(machine.revoke(&client.node_key()).unwrap());
    coord.restart().await; // a fresh map is pushed on reconnect
    machine.wait_ready(READY).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        !machine
            .peers()
            .iter()
            .any(|p| p.node_key == client.node_key())
    );
    let (mut r, mut w) = tokio::io::split(&mut s);
    let _ = w.write_all(b"after revoke").await;
    let mut buf = [0u8; 12];
    let res = tokio::time::timeout(Duration::from_secs(10), r.read_exact(&mut buf)).await;
    assert!(!matches!(res, Ok(Ok(_))), "a revoked client is cut");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_revoked_device_fails_fast_with_the_reason() {
    let dir = tempfile::tempdir().unwrap();
    let coord = FakeCoordinator::start(Mode::Account).await;
    let machine = node(&coord, NodeKind::Machine, dir.path(), "m", false).await;
    let mut cfg = MeshConfig::new(
        coord.url.clone(),
        NodeKind::Client,
        Some(dir.path().join("c.json")),
        static_auth(vec![("x-test-device".into(), "dev-c".into())]),
    );
    cfg.name = "c".into();
    // The reconnect after the relay's close waits up to ~11 s (backoff plus
    // the spread); the speed-up keeps that inside the deadline below.
    cfg.reconnect_speedup = FAST_RECONNECT;
    let client = Mesh::start(cfg).await.unwrap();
    client.wait_ready(READY).await.unwrap();
    serve_echo(&machine);
    wait_peer(&client, &machine.node_key()).await;
    let mut s = client
        .open_stream(&machine.node_key(), "echo", None)
        .await
        .unwrap();
    roundtrip(&mut s, 1024).await;

    // The relay revokes the device: its coordinator connection is closed
    // and every reconnect is refused with 403.
    coord.deny("x-test-device", "dev-c", &client.node_key());
    let t = std::time::Instant::now();
    while client.control_state().denied.is_none() {
        assert!(t.elapsed() < Duration::from_secs(10), "no denial seen");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // New streams fail at once, naming the refusal, instead of waiting
    // ~20 s on a machine that already dropped this device.
    let t = std::time::Instant::now();
    let err = client
        .open_stream(&machine.node_key(), "echo", None)
        .await
        .expect_err("a revoked device opens no stream");
    assert!(
        t.elapsed() < Duration::from_secs(1),
        "took {:?}",
        t.elapsed()
    );
    assert!(
        matches!(&err, Error::Refused(m) if m.contains("403")),
        "{err}"
    );
    // The open stream ends too.
    let (mut r, mut w) = tokio::io::split(&mut s);
    let _ = w.write_all(b"after revoke").await;
    let mut buf = [0u8; 12];
    let res = tokio::time::timeout(Duration::from_secs(3), r.read_exact(&mut buf)).await;
    assert!(
        matches!(res, Ok(Err(_))),
        "the open stream is closed: {res:?}"
    );

    // A new node for the same device (the reconnect after the cut) is
    // refused at once with the reason, not after the ready timeout.
    let t = std::time::Instant::now();
    let Err(err) = cua_mesh::dialer::Dialer::start(
        &coord.url,
        static_auth(vec![("x-test-device".into(), "dev-c".into())]),
        None,
        Duration::from_secs(10),
    )
    .await
    else {
        panic!("a revoked device's new node is refused");
    };
    assert!(
        t.elapsed() < Duration::from_secs(3),
        "took {:?}",
        t.elapsed()
    );
    assert!(
        matches!(&err, Error::Refused(m) if m.contains("403")),
        "{err}"
    );
}

/// A machine missing from the coordinator's map (an older cua-spacesd, or
/// one with the mesh off) is reported at once, so `prefer` falls back to
/// the relay's HTTPS path without waiting out the timeout; a machine that
/// is on the mesh is found.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_machine_off_the_mesh_is_reported_without_waiting() {
    let coord = FakeCoordinator::start(Mode::Account).await;
    let dir = tempfile::tempdir().unwrap();
    let machine = node(&coord, NodeKind::Machine, dir.path(), "m1", false).await;
    let client = node(&coord, NodeKind::Client, dir.path(), "c1", false).await;
    wait_peer(&client, &machine.node_key()).await;

    let started = std::time::Instant::now();
    let none = client
        .wait_machine_in_map("machine-not-on-mesh", Duration::from_secs(5))
        .await;
    assert!(none.is_none());
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "waited {:?} for a machine the map does not have",
        started.elapsed()
    );
    let found = client
        .wait_machine_in_map("machine-m1", Duration::from_secs(5))
        .await
        .expect("a machine on the mesh is found");
    assert_eq!(found.node_key, machine.node_key());
}

/// Two machines of one account (CUA-1783): each sees the other with the
/// machine grant, and one forwards a loopback port to a `port:<n>` service
/// on the other in both directions at once (a gang's ring), direct and
/// relayed. Without machine peering they never see each other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn machines_of_one_account_forward_ports_to_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let coord = FakeCoordinator::start(Mode::Account).await;
    let a = node(&coord, NodeKind::Machine, dir.path(), "a", false).await;
    let b = node(&coord, NodeKind::Machine, dir.path(), "b", false).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(a.machine("machine-b").is_none(), "no machine peering yet");

    coord.set_machine_peering(true);
    let b_info = a
        .wait_machine("machine-b", READY)
        .await
        .expect("b in a's map");
    let grant = b_info.grant.expect("a machine peer carries a grant");
    assert_eq!(grant.role, cua_mesh::proto::ROLE_MACHINE);
    let a_info = b
        .wait_machine("machine-a", READY)
        .await
        .expect("a in b's map");
    assert_eq!(a_info.node_key, a.node_key());

    // Each side serves `port:<n>` streams with an echo.
    for m in [&a, &b] {
        let m = m.clone();
        tokio::spawn(async move {
            while let Some(i) = m.accept().await {
                assert_eq!(
                    cua_mesh::proto::parse_port_service(&i.header.service),
                    Some(47012)
                );
                tokio::spawn(async move {
                    let (mut r, mut w) = tokio::io::split(i.stream);
                    let _ = tokio::io::copy(&mut r, &mut w).await;
                    let _ = w.shutdown().await;
                });
            }
        });
    }
    let service = cua_mesh::proto::port_service(47012);
    let ab = a.forward(b.node_key(), &service, None).await.unwrap();
    let ba = b.forward(a.node_key(), &service, None).await.unwrap();
    let echo = |local: std::net::SocketAddr, n: usize| async move {
        let mut tcp = tokio::net::TcpStream::connect(local).await.unwrap();
        let data: Vec<u8> = (0..n).map(|i| (i * 13) as u8).collect();
        let (mut r, mut w) = tcp.split();
        let mut got = vec![0u8; n];
        tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(async { w.write_all(&data).await.unwrap() }, async {
                r.read_exact(&mut got).await.unwrap()
            })
        })
        .await
        .expect("echo through the forward");
        assert_eq!(got, data);
    };
    tokio::join!(echo(ab.local, 1 << 20), echo(ba.local, 1 << 20));
    wait_path(&a, &b.node_key(), true, Duration::from_secs(10)).await;
    wait_path(&b, &a.node_key(), true, Duration::from_secs(10)).await;
    tokio::join!(echo(ab.local, 4 << 20), echo(ba.local, 4 << 20));

    // Machine peering off again: the peers leave both maps.
    coord.set_machine_peering(false);
    for _ in 0..100 {
        if a.machine("machine-b").is_none() && b.machine("machine-a").is_none() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("machines stayed peers after peering was turned off");
}

/// The control socket (CUA-1783): a job runner on machine A asks A's
/// mesh node for a forward to a port on machine B, uses it, and the
/// forward ends when the runner hangs up. An unknown machine is an error.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_control_socket_makes_forwards_that_live_with_the_connection() {
    let dir = tempfile::tempdir().unwrap();
    let coord = FakeCoordinator::start(Mode::Account).await;
    coord.set_machine_peering(true);
    let a = node(&coord, NodeKind::Machine, dir.path(), "a", false).await;
    let b = node(&coord, NodeKind::Machine, dir.path(), "b", false).await;
    let echo = b.clone();
    tokio::spawn(async move {
        while let Some(i) = echo.accept().await {
            assert_eq!(i.header.service, "port:47012");
            tokio::spawn(async move {
                let (mut r, mut w) = tokio::io::split(i.stream);
                let _ = tokio::io::copy(&mut r, &mut w).await;
            });
        }
    });
    let sock = dir.path().join("host").join(cua_mesh::gang::CONTROL_SOCKET);
    let server = cua_mesh::gang::serve_control(a.clone(), &sock).unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let mut ctl = cua_mesh::gang::ControlClient::connect(&sock).await.unwrap();
    let f = ctl.forward("machine-b", 47012).await.unwrap();
    assert!(f.local.ip().is_loopback());
    assert_eq!(f.path, "direct", "loopback peers find a direct path");
    assert_eq!(f.peer, "b");
    let mut tcp = tokio::net::TcpStream::connect(f.local).await.unwrap();
    tcp.write_all(b"ring").await.unwrap();
    let mut got = [0u8; 4];
    tokio::time::timeout(Duration::from_secs(20), tcp.read_exact(&mut got))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&got, b"ring");
    let err = ctl.forward("machine-nope", 47012).await.unwrap_err();
    assert!(err.contains("not on this machine's mesh"), "{err}");

    // The runner hangs up: its forwards stop listening.
    drop(ctl);
    let mut gone = false;
    for _ in 0..50 {
        if tokio::net::TcpStream::connect(f.local).await.is_err() {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(gone, "the forward outlived its control connection");
    server.abort();
}

/// The control socket reports how traffic reaches each other machine and
/// takes a path pin; lifting the pin goes back to automatic.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_control_socket_reports_paths_and_takes_a_pin() {
    let dir = tempfile::tempdir().unwrap();
    let coord = FakeCoordinator::start(Mode::Account).await;
    coord.set_machine_peering(true);
    let a = node(&coord, NodeKind::Machine, dir.path(), "a", false).await;
    let _b = node(&coord, NodeKind::Machine, dir.path(), "b", false).await;
    let sock = dir.path().join("host").join(cua_mesh::gang::CONTROL_SOCKET);
    let server = cua_mesh::gang::serve_control(a.clone(), &sock).unwrap();
    let mut ctl = cua_mesh::gang::ControlClient::connect(&sock).await.unwrap();

    let (prefer, _paths) = ctl.status().await.unwrap();
    assert_eq!(prefer, cua_mesh::Prefer::Auto);

    ctl.set_prefer(cua_mesh::Prefer::Relay).await.unwrap();
    assert_eq!(a.prefer(), cua_mesh::Prefer::Relay);
    let (prefer, paths) = ctl.status().await.unwrap();
    assert_eq!(prefer, cua_mesh::Prefer::Relay);
    for p in paths {
        assert_ne!(p.kind, "lan", "a relay pin keeps traffic off direct paths");
    }

    ctl.set_prefer(cua_mesh::Prefer::Auto).await.unwrap();
    assert_eq!(a.prefer(), cua_mesh::Prefer::Auto);
    server.abort();
}

/// Bulk rank traffic (CUA-1783): 256 MiB one way through a machine's
/// loopback forward, spliced on the other machine to a local TCP sink.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_forward_carries_bulk_traffic_to_a_local_port() {
    let dir = tempfile::tempdir().unwrap();
    let coord = FakeCoordinator::start(Mode::Account).await;
    coord.set_machine_peering(true);
    let a = node(&coord, NodeKind::Machine, dir.path(), "a", false).await;
    let b = node(&coord, NodeKind::Machine, dir.path(), "b", false).await;
    // B's "gang member": counts bytes, then answers one byte.
    let sink = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sink_addr = sink.local_addr().unwrap();
    const N: usize = 256 << 20;
    let counted = tokio::spawn(async move {
        let (mut s, _) = sink.accept().await.unwrap();
        let mut buf = vec![0u8; 1 << 20];
        let mut got = 0usize;
        while got < N {
            let n = s.read(&mut buf).await.unwrap();
            assert!(n > 0, "the stream ended after {got} bytes");
            got += n;
        }
        s.write_all(b"k").await.unwrap();
        got
    });
    let mb = b.clone();
    tokio::spawn(async move {
        while let Some(i) = mb.accept().await {
            tokio::spawn(async move {
                let mut tcp = tokio::net::TcpStream::connect(sink_addr).await.unwrap();
                let mut st = i.stream;
                let _ = tokio::io::copy_bidirectional(&mut st, &mut tcp).await;
            });
        }
    });
    b.machine("machine-a");
    let f = a
        .forward(
            a.wait_machine("machine-b", READY).await.unwrap().node_key,
            "port:1",
            None,
        )
        .await
        .unwrap();
    let mut tcp = tokio::net::TcpStream::connect(f.local).await.unwrap();
    let block = vec![0u8; 1 << 20];
    let t = std::time::Instant::now();
    for _ in 0..(N >> 20) {
        tcp.write_all(&block).await.unwrap();
    }
    let mut k = [0u8; 1];
    tokio::time::timeout(Duration::from_secs(120), tcp.read_exact(&mut k))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(counted.await.unwrap(), N);
    println!("256 MiB in {:?}", t.elapsed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_the_relay_keeps_replacing_stops_retrying_and_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let coord = FakeCoordinator::start(Mode::Account).await;
    coord.close_after_welcome(Some((
        cua_mesh::proto::CLOSE_REPLACED,
        "replaced: another connection with the same node key took over",
    )));
    let mut cfg = MeshConfig::new(
        coord.url.clone(),
        NodeKind::Client,
        Some(dir.path().join("c.json")),
        static_auth(vec![]),
    );
    cfg.reconnect_speedup = 1000;
    let client = Mesh::start(cfg).await.unwrap();
    let t = std::time::Instant::now();
    let reason = loop {
        if let Some(r) = client.control_state().denied {
            break r;
        }
        assert!(t.elapsed() < Duration::from_secs(20), "it never gave up");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(reason.contains("another copy of Spaces"), "{reason}");
    // It stopped: no connect after the third.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(coord.welcomes(), 3);
    let last = client.control_state().last_error.unwrap();
    assert!(last.contains("4001") && last.contains("replaced"), "{last}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_dropped_for_other_reasons_keeps_reconnecting() {
    let dir = tempfile::tempdir().unwrap();
    let coord = FakeCoordinator::start(Mode::Account).await;
    coord.close_after_welcome(Some((
        cua_mesh::proto::CLOSE_RELAY_CHANGED,
        "relay changed",
    )));
    let mut cfg = MeshConfig::new(
        coord.url.clone(),
        NodeKind::Client,
        Some(dir.path().join("c.json")),
        static_auth(vec![]),
    );
    cfg.reconnect_speedup = 1000;
    let client = Mesh::start(cfg).await.unwrap();
    let t = std::time::Instant::now();
    while coord.welcomes() < 5 {
        assert!(t.elapsed() < Duration::from_secs(20), "it stopped retrying");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(client.control_state().denied.is_none());
}

/// A dial to a machine the map lists offline fails, but once the map lists
/// it online again the next stream dials it at once, instead of answering
/// with the old failure for a few seconds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_machine_back_online_is_dialed_again_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let coord = FakeCoordinator::start(Mode::Account).await;
    let machine = node(&coord, NodeKind::Machine, dir.path(), "m", false).await;
    let key = machine.node_key();
    let client = node(&coord, NodeKind::Client, dir.path(), "c", false).await;
    wait_peer(&client, &key).await;
    machine.shutdown();
    drop(machine);
    let online = |c: &Mesh| c.machine("machine-m").is_some_and(|p| p.online);
    for _ in 0..100 {
        if !online(&client) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!online(&client), "the map never listed the machine offline");
    // The dial times out (only that is remembered) and starts the hold.
    let failed_at = std::time::Instant::now();
    assert!(client.open_stream(&key, "echo", None).await.is_err());

    // The same machine (same identity) comes back.
    let machine = node(&coord, NodeKind::Machine, dir.path(), "m", false).await;
    assert_eq!(machine.node_key(), key);
    serve_echo(&machine);
    for _ in 0..100 {
        if online(&client) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(online(&client), "the map never listed the machine online");
    // Inside the hold, or this test passes without the fix.
    assert!(failed_at.elapsed() < Duration::from_secs(5));
    let mut s = client
        .open_stream(&key, "echo", None)
        .await
        .expect("a machine back online is dialed again");
    roundtrip(&mut s, 1024).await;
}

/// A stream carries the role its peer had when it was opened, so a changed
/// role ends the streams open then; the next one has the new role.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_changed_role_ends_the_streams_opened_with_the_old_one() {
    let dir = tempfile::tempdir().unwrap();
    let coord = FakeCoordinator::start(Mode::Account).await;
    let machine = node(&coord, NodeKind::Machine, dir.path(), "m", true).await;
    let client = node(&coord, NodeKind::Client, dir.path(), "c", true).await;
    wait_peer(&client, &machine.node_key()).await;
    let roles = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (m, seen) = (machine.clone(), roles.clone());
    tokio::spawn(async move {
        while let Some(incoming) = m.accept().await {
            let role = incoming.peer.grant.as_ref().map(|g| g.role.clone());
            seen.lock().unwrap().push(role.unwrap_or_default());
            tokio::spawn(async move {
                let (mut r, mut w) = tokio::io::split(incoming.stream);
                let _ = tokio::io::copy(&mut r, &mut w).await;
            });
        }
    });
    let key = machine.node_key();
    let open = || client.open_stream(&key, "echo", None);
    let mut s = open().await.unwrap();
    roundtrip(&mut s, 1024).await;
    // A map that changes nothing for the peer leaves its stream alone.
    coord.set_client_role("owner");
    tokio::time::sleep(Duration::from_millis(300)).await;
    roundtrip(&mut s, 1024).await;

    coord.set_client_role("viewer");
    let mut buf = [0u8; 1];
    let ended = tokio::time::timeout(Duration::from_secs(5), s.read(&mut buf)).await;
    assert!(
        matches!(ended, Ok(Ok(0) | Err(_))),
        "the stream opened as owner is still open"
    );
    let mut s = open().await.unwrap();
    roundtrip(&mut s, 1024).await;
    assert_eq!(*roles.lock().unwrap(), ["owner", "viewer"]);
    client.shutdown();
    machine.shutdown();
}

/// A node dropped without `shutdown` (a start its caller gave up on) leaves
/// the coordinator: kept running, it would fight the next node for the
/// identity they share.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_node_leaves_the_coordinator() {
    let coordinator = FakeCoordinator::start(Mode::Account).await;
    let mesh = Mesh::start(MeshConfig::new(
        coordinator.url.clone(),
        NodeKind::Client,
        None,
        static_auth(Vec::new()),
    ))
    .await
    .unwrap();
    mesh.wait_ready(Duration::from_secs(10)).await.unwrap();
    assert_eq!(coordinator.connected(), 1);
    drop(mesh);
    for _ in 0..100 {
        if coordinator.connected() == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the dropped node is still connected");
}

/// Two nodes, a forward from one to the other and a connection through it
/// that carried a few bytes: the local socket and the peer's stream.
async fn spliced(
    dir: &std::path::Path,
) -> (
    FakeCoordinator,
    [Mesh; 2],
    cua_mesh::Forward,
    tokio::net::TcpStream,
    cua_mesh::MeshStream,
) {
    let coord = FakeCoordinator::start(Mode::Account).await;
    let machine = node(&coord, NodeKind::Machine, dir, "m", false).await;
    let client = node(&coord, NodeKind::Client, dir, "c", false).await;
    wait_peer(&client, &machine.node_key()).await;
    let fwd = client
        .forward(machine.node_key(), "echo", None)
        .await
        .unwrap();
    let mut tcp = tokio::net::TcpStream::connect(fwd.local).await.unwrap();
    tcp.write_all(b"ping").await.unwrap();
    let mut far = tokio::time::timeout(READY, machine.accept())
        .await
        .unwrap()
        .unwrap()
        .stream;
    let mut got = [0u8; 4];
    far.read_exact(&mut got).await.unwrap();
    far.write_all(b"half").await.unwrap();
    tcp.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"half");
    (coord, [machine, client], fwd, tcp, far)
}

/// A read that must fail: the transfer was cut, so a clean end (`Ok(0)`)
/// would pass off what arrived as all of it.
async fn assert_cut(from: &mut (impl tokio::io::AsyncRead + Unpin), what: &str) {
    let mut rest = [0u8; 16];
    let end = tokio::time::timeout(READY, from.read(&mut rest))
        .await
        .unwrap_or_else(|_| panic!("{what}: still open"));
    assert!(
        end.is_err(),
        "{what}: a cut transfer ended cleanly: {end:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_forward_passes_on_that_its_stream_broke() {
    let dir = tempfile::tempdir().unwrap();
    let (_coord, _nodes, _fwd, mut tcp, mut far) = spliced(dir.path()).await;
    far.writer_mut().reset(9u32.into()).unwrap();
    assert_cut(&mut tcp, "stream reset").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_forward_passes_on_that_its_client_broke() {
    let dir = tempfile::tempdir().unwrap();
    let (_coord, _nodes, _fwd, tcp, mut far) = spliced(dir.path()).await;
    tcp.set_zero_linger().unwrap();
    drop(tcp);
    assert_cut(&mut far, "client reset").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_forward_cuts_both_sides() {
    let dir = tempfile::tempdir().unwrap();
    let (_coord, _nodes, fwd, mut tcp, mut far) = spliced(dir.path()).await;
    drop(fwd);
    assert_cut(&mut tcp, "local side").await;
    assert_cut(&mut far, "mesh side").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_forward_connection_ends_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let (_coord, _nodes, _fwd, mut tcp, mut far) = spliced(dir.path()).await;
    let body = vec![7u8; 3 << 20];
    let sent = body.clone();
    let far = tokio::spawn(async move {
        far.write_all(&sent).await.unwrap();
        far.shutdown().await.unwrap();
        let mut rest = Vec::new();
        far.read_to_end(&mut rest).await.unwrap();
        rest
    });
    let mut got = Vec::new();
    tcp.read_to_end(&mut got).await.unwrap();
    assert!(got == body, "{} of {} bytes", got.len(), body.len());
    tcp.write_all(b"bye").await.unwrap();
    drop(tcp);
    assert_eq!(far.await.unwrap(), b"bye");
}

/// At the relay's monthly limit, a node pinned to the relay moves to a direct
/// path and its open stream goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn at_the_relay_limit_relayed_streams_move_to_a_direct_path() {
    let dir = tempfile::tempdir().unwrap();
    let coord = FakeCoordinator::start(Mode::Account).await;
    let machine = node(&coord, NodeKind::Machine, dir.path(), "m", false).await;
    let client = node(&coord, NodeKind::Client, dir.path(), "c", false).await;
    for m in [&machine, &client] {
        m.set_prefer(cua_mesh::Prefer::Relay);
    }
    serve_echo(&machine);
    wait_peer(&client, &machine.node_key()).await;
    let mut s = client
        .open_stream(&machine.node_key(), "echo", None)
        .await
        .unwrap();
    roundtrip(&mut s, 64 * 1024).await;
    assert!(coord.relayed_bytes() > 64 * 1024);
    assert_eq!(client.relay_unavailable(), None);

    coord.set_relay_limited(true);
    roundtrip(&mut s, 64 * 1024).await;
    assert!(
        client
            .relay_unavailable()
            .is_some_and(|why| why.contains("monthly limit")),
    );
    wait_path(&client, &machine.node_key(), true, READY).await;
}

/// Without a direct path, the limit is the error, for a new stream and for
/// one that was open.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn at_the_relay_limit_a_peer_without_a_direct_path_fails_with_the_reason() {
    let dir = tempfile::tempdir().unwrap();
    let coord = FakeCoordinator::start(Mode::Account).await;
    coord.disable_discovery();
    let machine = node(&coord, NodeKind::Machine, dir.path(), "m", false).await;
    let client = node(&coord, NodeKind::Client, dir.path(), "c", false).await;
    serve_echo(&machine);
    wait_peer(&client, &machine.node_key()).await;
    let mut open = client
        .open_stream(&machine.node_key(), "echo", None)
        .await
        .unwrap();
    roundtrip(&mut open, 1024).await;

    coord.set_relay_limited(true);
    open.write_all(b"x").await.unwrap();
    let mut byte = [0u8; 1];
    let ended = tokio::time::timeout(Duration::from_secs(15), open.read_exact(&mut byte))
        .await
        .expect("the stream ends instead of hanging");
    assert!(ended.is_err());

    let started = std::time::Instant::now();
    let err = client
        .open_stream(&machine.node_key(), "echo", None)
        .await
        .expect_err("no path");
    assert!(
        err.to_string().contains("relay monthly limit reached"),
        "{err}"
    );
    assert!(started.elapsed() < Duration::from_secs(12));
    assert!(client.control_state().connected);
    let status = client.status();
    assert!(status.relay_unavailable.is_some());
    assert!(status.peers[0].why.contains("monthly limit"), "{status:?}");
}

/// A relay that comes back with room again is used at once: what it said on
/// the connection before does not hold traffic back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_relay_that_comes_back_with_room_carries_traffic_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let coord = FakeCoordinator::start(Mode::Account).await;
    coord.disable_discovery();
    let machine = node(&coord, NodeKind::Machine, dir.path(), "m", false).await;
    let client = node(&coord, NodeKind::Client, dir.path(), "c", false).await;
    serve_echo(&machine);
    wait_peer(&client, &machine.node_key()).await;
    coord.set_relay_limited(true);
    client
        .open_stream(&machine.node_key(), "echo", None)
        .await
        .expect_err("no path");
    assert!(client.relay_unavailable().is_some());

    let welcomes = coord.welcomes();
    coord.set_relay_limited(false);
    coord.restart().await;
    // Well within the time the notice holds traffic back.
    let back = async {
        while coord.welcomes() < welcomes + 2 || !client.control_state().connected {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        wait_peer(&client, &machine.node_key()).await;
        assert_eq!(client.relay_unavailable(), None);
        let mut s = client
            .open_stream(&machine.node_key(), "echo", None)
            .await
            .expect("the relay carries it");
        roundtrip(&mut s, 64 * 1024).await;
    };
    tokio::time::timeout(Duration::from_secs(18), back)
        .await
        .expect("traffic resumes");
}
