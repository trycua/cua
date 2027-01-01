// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Clients and peers that misbehave: what they may hold, and for how long.
//!
//! Tests of long timeouts set everything up in real time and then pause the
//! clock, so that it jumps to the next timer whenever nothing else happens.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cua_spacesd_socks::{peer_only, serve_forward, serve_socks, Frame, Hub, Policy, Route};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(unix)]
use tokio::net::TcpSocket;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;

const SOON: Duration = Duration::from_secs(20);

async fn socks(hub: &Hub, policy: Policy) -> (SocketAddr, JoinHandle<std::io::Result<()>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    (
        addr,
        tokio::spawn(serve_socks(listener, hub.clone(), policy)),
    )
}

fn direct() -> Policy {
    Arc::new(|_, _| Route::Direct)
}

/// The peer's end of a hub, frame by frame.
struct Peer {
    to_hub: mpsc::Sender<Vec<u8>>,
    from_hub: mpsc::Receiver<Vec<u8>>,
}

impl Peer {
    async fn attach(hub: &Hub) -> Self {
        let (to_hub, mut rx) = mpsc::channel::<Vec<u8>>(1);
        let (tx, from_hub) = mpsc::channel::<Vec<u8>>(1);
        let source = futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx));
        let sink = Box::pin(futures_util::sink::unfold(tx, |tx, m: Vec<u8>| async {
            tx.send(m).await.map_err(|_| ())?;
            Ok::<_, ()>(tx)
        }));
        let run = hub.clone();
        tokio::spawn(async move { run.run_peer(source, sink).await });
        while !hub.is_connected() {
            tokio::task::yield_now().await;
        }
        Self { to_hub, from_hub }
    }

    async fn send(&self, frame: Frame) {
        self.to_hub.send(frame.encode()).await.unwrap();
    }

    async fn next(&mut self) -> Frame {
        Frame::decode(&self.from_hub.recv().await.expect("hub open")).unwrap()
    }

    async fn opened(&mut self) -> u32 {
        let frame = timeout(SOON, self.next()).await.expect("an OPEN");
        let Frame::Open { stream, .. } = frame else {
            panic!("not an open: {frame:?}");
        };
        stream
    }
}

/// `CONNECT` to `atyp` + `address`, port 80 unless `port`.
fn request(atyp: u8, address: &[u8], port: u16) -> Vec<u8> {
    let mut bytes = vec![5, 1, 0, 5, 1, 0, atyp];
    bytes.extend_from_slice(address);
    bytes.extend_from_slice(&port.to_be_bytes());
    bytes
}

fn name(name: &[u8]) -> Vec<u8> {
    let mut address = vec![name.len() as u8];
    address.extend_from_slice(name);
    request(3, &address, 80)
}

async fn send(socks: SocketAddr, bytes: &[u8]) -> TcpStream {
    let mut client = TcpStream::connect(socks).await.unwrap();
    client.write_all(bytes).await.unwrap();
    client
}

/// The code of the reply, after the greeting's answer.
async fn reply(client: &mut TcpStream) -> u8 {
    let mut answer = [0u8; 12];
    client.read_exact(&mut answer).await.unwrap();
    assert_eq!(answer[..3], [5, 0, 5]);
    answer[3]
}

/// Whether the other side closed `client`.
async fn closed(client: &mut TcpStream) -> bool {
    matches!(client.read(&mut [0u8; 1]).await, Ok(0) | Err(_))
}

/// A direct connection through a proxy: client, target and the proxy.
async fn direct_pair() -> (TcpStream, TcpStream, JoinHandle<std::io::Result<()>>) {
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = target.local_addr().unwrap().port();
    let (at, server) = socks(&Hub::new(), direct()).await;
    let mut client = send(at, &request(1, &[127, 0, 0, 1], port)).await;
    assert_eq!(reply(&mut client).await, 0);
    (client, target.accept().await.unwrap().0, server)
}

/// Lets loopback deliver what was just sent, then pauses the clock.
async fn settle_and_pause() {
    tokio::time::sleep(Duration::from_millis(300)).await;
    tokio::time::pause();
}

/// Runs `it` for [`SOON`] at most, whatever the paused clock says: a timer of
/// the test would fire when that clock jumps while a socket's event is still on
/// its way.
async fn in_real_time<T>(it: impl std::future::Future<Output = T>) -> Option<T> {
    let (late, on_late) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        std::thread::sleep(SOON);
        let _ = late.send(());
    });
    tokio::select! {
        done = it => Some(done),
        _ = on_late => None,
    }
}

/// Runs `test` of this file in its own process with `files` as its limit of
/// open files. True in that process.
#[cfg(unix)]
fn with_open_files(files: u32, test: &str) -> bool {
    const CHILD: &str = "CUA_SOCKS_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let status = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            &format!("ulimit -Sn {files} && exec \"$0\" --exact {test} --nocapture"),
        ])
        .arg(std::env::current_exe().unwrap())
        .env(CHILD, "1")
        .status()
        .unwrap();
    assert!(status.success(), "{test} with {files} open files: {status}");
    false
}

#[cfg(unix)]
#[tokio::test]
async fn running_out_of_files_does_not_end_the_listener() {
    if !with_open_files(64, "running_out_of_files_does_not_end_the_listener") {
        return;
    }
    let (at, server) = socks(&Hub::new(), peer_only()).await;
    let client = TcpSocket::new_v4().unwrap();
    let mut files = Vec::new();
    while let Ok(file) = std::fs::File::open("/dev/null") {
        files.push(file);
    }
    // Some systems drop the connection they had no file for.
    let _refused = client.connect(at).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(files);
    assert!(!server.is_finished(), "the listener ended");
    let mut client = send(at, &name(b"example.com")).await;
    assert_eq!(timeout(SOON, reply(&mut client)).await.unwrap(), 3);
}

#[cfg(unix)]
#[tokio::test]
async fn open_connections_are_bounded() {
    /// `MAX_CONNECTIONS` of the crate.
    const MAX: usize = 1024;
    if !with_open_files(4096, "open_connections_are_bounded") {
        return;
    }
    let hub = Hub::new();
    let (at, _server) = socks(&hub, peer_only()).await;
    let mut peer = Peer::attach(&hub).await;
    let mut open = Vec::new();
    for _ in 0..MAX {
        let mut client = send(at, &name(b"example.com")).await;
        let stream = peer.opened().await;
        peer.send(Frame::OpenOk { stream }).await;
        assert_eq!(reply(&mut client).await, 0);
        open.push(client);
    }
    let mut waiting = send(at, &[5, 1, 0]).await;
    let mut answer = [0u8; 2];
    let early = timeout(
        Duration::from_millis(500),
        waiting.read_exact(&mut answer[..]),
    )
    .await;
    assert!(early.is_err(), "served one connection too many");
    // It is served as soon as another one ends.
    drop(open.pop());
    let Frame::Close { stream } = peer.next().await else {
        panic!("not a close");
    };
    peer.send(Frame::Close { stream }).await;
    timeout(SOON, waiting.read_exact(&mut answer))
        .await
        .expect("served in time")
        .unwrap();
    assert_eq!(answer, [5, 0]);
}

#[tokio::test]
async fn an_unfinished_handshake_is_closed() {
    let (at, _server) = socks(&Hub::new(), peer_only()).await;
    let whole = name(b"example.com");
    let mut clients = Vec::new();
    for sent in [0, 1, 2, 4, 8, whole.len() - 1] {
        clients.push((sent, send(at, &whole[..sent]).await));
    }
    settle_and_pause().await;
    for (sent, client) in &mut clients {
        let ended = in_real_time(async { while !closed(client).await {} }).await;
        assert!(ended.is_some(), "still open after {sent} bytes");
    }
}

#[tokio::test]
async fn a_stopped_listener_closes_its_direct_connections() {
    let (mut client, mut target, server) = direct_pair().await;
    client.write_all(b"x").await.unwrap();
    assert_eq!(target.read_u8().await.unwrap(), b'x');
    server.abort();
    assert!(timeout(SOON, closed(&mut client)).await.expect("client"));
    assert!(timeout(SOON, closed(&mut target)).await.expect("target"));
}

#[tokio::test]
async fn a_half_closed_direct_connection_ends_when_nothing_moves() {
    let (mut client, mut target, _server) = direct_pair().await;
    client.shutdown().await.unwrap();
    assert_eq!(target.read(&mut [0u8; 1]).await.unwrap(), 0);
    // The answer still arrives.
    target.write_all(b"late").await.unwrap();
    let mut late = [0u8; 4];
    client.read_exact(&mut late).await.unwrap();
    assert_eq!(&late, b"late");
    settle_and_pause().await;
    assert!(in_real_time(closed(&mut client)).await.expect("closed"));
}

#[tokio::test]
async fn an_open_the_peer_does_not_answer_times_out() {
    let hub = Hub::new();
    let (at, _server) = socks(&hub, peer_only()).await;
    let mut peer = Peer::attach(&hub).await;
    let mut client = send(at, &name(b"example.com")).await;
    let stream = peer.opened().await;
    settle_and_pause().await;
    let code = in_real_time(reply(&mut client)).await.expect("a reply");
    assert_eq!(code, 4);
    assert_eq!(peer.next().await, Frame::Close { stream });
}

#[tokio::test]
async fn the_peer_lets_go_of_a_target_whose_client_left() {
    let hub = Hub::new();
    let (at, _server) = socks(&hub, peer_only()).await;
    let mut peer = Peer::attach(&hub).await;
    // Closed with the greeting's answer unread: the proxy's reply fails.
    let client = send(at, &name(b"example.com")).await;
    let stream = peer.opened().await;
    client.readable().await.unwrap();
    drop(client);
    tokio::time::sleep(Duration::from_millis(100)).await;
    peer.send(Frame::OpenOk { stream }).await;
    let frame = timeout(SOON, peer.next()).await.expect("a CLOSE");
    assert_eq!(frame, Frame::Close { stream });
}

#[tokio::test]
async fn a_client_that_does_not_read_does_not_hold_the_others() {
    let hub = Hub::new();
    let (at, _server) = socks(&hub, peer_only()).await;
    let mut peer = Peer::attach(&hub).await;
    let mut clients = Vec::new();
    let mut streams = Vec::new();
    for _ in 0..2 {
        let mut client = send(at, &name(b"example.com")).await;
        let stream = peer.opened().await;
        peer.send(Frame::OpenOk { stream }).await;
        assert_eq!(reply(&mut client).await, 0);
        clients.push(client);
        streams.push(stream);
    }
    settle_and_pause().await;
    let to_hub = peer.to_hub.clone();
    let (stalled, other) = (streams[0], streams[1]);
    tokio::spawn(async move {
        let flood = Frame::Data {
            stream: stalled,
            bytes: vec![0; 256 * 1024],
        }
        .encode();
        for _ in 0..256 {
            to_hub.send(flood.clone()).await.unwrap();
        }
        let hi = Frame::Data {
            stream: other,
            bytes: b"hi".to_vec(),
        };
        to_hub.send(hi.encode()).await.unwrap();
        std::future::pending::<()>().await;
    });
    let mut hi = [0u8; 2];
    in_real_time(clients[1].read_exact(&mut hi))
        .await
        .expect("the other client is served")
        .unwrap();
    assert_eq!(&hi, b"hi");
    assert_eq!(peer.next().await, Frame::Close { stream: stalled });
    assert!(hub.is_connected());
}

/// They are waited for at the same time, not one after the other: the channel
/// would stand still for as many timeouts as there are such clients.
#[tokio::test]
async fn clients_that_do_not_read_hold_the_others_only_once() {
    const STALLED: usize = 6;
    let hub = Hub::new();
    let (at, _server) = socks(&hub, peer_only()).await;
    let mut peer = Peer::attach(&hub).await;
    let mut clients = Vec::new();
    let mut streams = Vec::new();
    for _ in 0..=STALLED {
        let mut client = send(at, &name(b"example.com")).await;
        let stream = peer.opened().await;
        peer.send(Frame::OpenOk { stream }).await;
        assert_eq!(reply(&mut client).await, 0);
        clients.push(client);
        streams.push(stream);
    }
    settle_and_pause().await;
    let to_hub = peer.to_hub.clone();
    let other = streams.pop().unwrap();
    let flood = tokio::spawn(async move {
        let started = tokio::time::Instant::now();
        for _ in 0..128 {
            for stream in &streams {
                let bytes = vec![0; 256 * 1024];
                let flood = Frame::Data {
                    stream: *stream,
                    bytes,
                };
                to_hub.send(flood.encode()).await.unwrap();
            }
        }
        let hi = Frame::Data {
            stream: other,
            bytes: b"hi".to_vec(),
        };
        to_hub.send(hi.encode()).await.unwrap();
        // Goes out once the hub has taken the one before.
        let last = Frame::Close { stream: 0 };
        to_hub.send(last.encode()).await.unwrap();
        (started.elapsed(), to_hub)
    });
    // Its CLOSE frames are taken, or they would hold up the hub too.
    tokio::spawn(async move { while peer.from_hub.recv().await.is_some() {} });
    let mut hi = [0u8; 2];
    in_real_time(clients[STALLED].read_exact(&mut hi))
        .await
        .expect("the other client is served")
        .unwrap();
    let (waited, _to_hub) = flood.await.unwrap();
    assert!(waited < Duration::from_secs(20), "waited {waited:?}");
}

#[tokio::test]
async fn a_client_may_write_everything_before_it_reads() {
    const FRAMES: usize = 60;
    const FRAME: usize = 512 * 1024;
    let hub = Hub::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    tokio::spawn(serve_forward(listener, hub.clone(), "fs".into(), 0));
    let mut peer = Peer::attach(&hub).await;
    let mut client = TcpStream::connect(at).await.unwrap();
    let stream = peer.opened().await;
    peer.send(Frame::OpenOk { stream }).await;
    for _ in 0..FRAMES {
        let bytes = vec![1; FRAME];
        peer.send(Frame::Data { stream, bytes }).await;
    }
    let received = tokio::spawn(async move {
        let mut n = 0;
        while n < FRAMES * FRAME {
            let Frame::Data { bytes, .. } = peer.next().await else {
                panic!("not data");
            };
            n += bytes.len();
        }
        peer
    });
    timeout(SOON, client.write_all(&vec![2; FRAMES * FRAME]))
        .await
        .expect("the upload does not wait for the download")
        .unwrap();
    let _peer = timeout(SOON, received).await.unwrap().unwrap();
    let mut all = vec![0; FRAMES * FRAME];
    timeout(SOON, client.read_exact(&mut all))
        .await
        .unwrap()
        .unwrap();
    assert!(all.iter().all(|b| *b == 1));
}

#[tokio::test]
async fn what_the_peer_sent_arrives_after_the_client_is_done_sending() {
    let hub = Hub::new();
    let (at, _server) = socks(&hub, peer_only()).await;
    let mut peer = Peer::attach(&hub).await;
    let mut client = send(at, &name(b"example.com")).await;
    let stream = peer.opened().await;
    peer.send(Frame::OpenOk { stream }).await;
    assert_eq!(reply(&mut client).await, 0);
    client.shutdown().await.unwrap();
    assert_eq!(peer.next().await, Frame::Close { stream });
    let bytes = b"answer".to_vec();
    peer.send(Frame::Data { stream, bytes }).await;
    peer.send(Frame::Close { stream }).await;
    let mut answer = Vec::new();
    timeout(SOON, client.read_to_end(&mut answer))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answer, b"answer");
}

#[tokio::test]
async fn a_peer_that_takes_nothing_more_is_detached() {
    let hub = Hub::new();
    let (at, _server) = socks(&hub, peer_only()).await;
    let sink = Box::pin(futures_util::sink::unfold((), |_, _: Vec<u8>| async {
        Err::<(), ()>(())
    }));
    let run = hub.clone();
    let run =
        tokio::spawn(async move { run.run_peer(futures_util::stream::pending(), sink).await });
    while !hub.is_connected() {
        tokio::task::yield_now().await;
    }
    let mut client = send(at, &name(b"example.com")).await;
    assert_ne!(timeout(SOON, reply(&mut client)).await.unwrap(), 0);
    timeout(SOON, run).await.expect("the peer ended").unwrap();
    assert!(!hub.is_connected());
}

#[tokio::test]
async fn a_name_that_cannot_be_a_host_is_refused() {
    let hub = Hub::new();
    let (at, _server) = socks(&hub, peer_only()).await;
    let mut peer = Peer::attach(&hub).await;
    for bad in [&b""[..], b".", b"\xff\xfe", b"a\0b", b"a\r\nb", b"a b"] {
        let mut client = send(at, &name(bad)).await;
        let code = timeout(Duration::from_secs(5), reply(&mut client)).await;
        assert_eq!(code.ok(), Some(1), "{bad:?}");
    }
    assert!(peer.from_hub.try_recv().is_err(), "nothing was opened");
}

#[tokio::test]
async fn the_policy_sees_one_spelling_of_a_host() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let policy: Policy = Arc::new(move |host, _| {
        log.lock().unwrap().push(host.to_owned());
        Route::Reject
    });
    let (at, _server) = socks(&Hub::new(), policy).await;
    let mapped: std::net::Ipv6Addr = "::ffff:169.254.169.254".parse().unwrap();
    for bytes in [
        request(4, &mapped.octets(), 80),
        name(b"::ffff:127.0.0.1"),
        name(b"git.corp.example."),
        request(4, &std::net::Ipv6Addr::LOCALHOST.octets(), 80),
    ] {
        assert_eq!(reply(&mut send(at, &bytes).await).await, 2);
    }
    assert_eq!(
        *seen.lock().unwrap(),
        ["169.254.169.254", "127.0.0.1", "git.corp.example", "::1"]
    );
}

/// A resolver reads all of these as an address. The policy has to see it, and
/// it is what is connected to.
#[tokio::test]
async fn an_address_written_as_a_name_is_seen_as_an_address() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let policy: Policy = Arc::new(move |host, _| {
        log.lock().unwrap().push(host.to_owned());
        Route::Peer
    });
    let hub = Hub::new();
    let (at, _server) = socks(&hub, policy).await;
    let mut peer = Peer::attach(&hub).await;
    for (spelling, address) in [
        (&b"127.1"[..], "127.0.0.1"),
        (b"2130706433", "127.0.0.1"),
        (b"0x7f000001", "127.0.0.1"),
        (b"0177.0.0.01", "127.0.0.1"),
        (b"0xA9.254.0xa9fe", "169.254.169.254"),
        (b"169.254.169.254.", "169.254.169.254"),
        (b"[::1]", "::1"),
        (b"[::ffff:169.254.169.254]", "169.254.169.254"),
    ] {
        let mut client = send(at, &name(spelling)).await;
        let Frame::Open { stream, host, .. } = peer.next().await else {
            panic!("not an open");
        };
        assert_eq!(host, address, "{spelling:?}");
        assert_eq!(seen.lock().unwrap().pop().unwrap(), address);
        peer.send(Frame::OpenErr {
            stream,
            reason: String::new(),
        })
        .await;
        assert_eq!(reply(&mut client).await, 5);
        assert_eq!(peer.next().await, Frame::Close { stream });
    }
    // Names that only look like it stay names, in one spelling for the policy.
    for (spelling, rule) in [
        (&b"08.example"[..], "08.example"),
        (b"1.2.3.4.example", "1.2.3.4.example"),
        (b"0xg", "0xg"),
        (b"Git.Corp.Example.", "git.corp.example"),
    ] {
        let _client = send(at, &name(spelling)).await;
        let Frame::Open { host, .. } = peer.next().await else {
            panic!("not an open");
        };
        assert_eq!(host.as_bytes(), spelling);
        assert_eq!(seen.lock().unwrap().pop().unwrap(), rule);
    }
}

/// Some resolvers read these as addresses (`6425673729` as 127.0.0.1), so a
/// rule about addresses would not see where the connection goes.
#[tokio::test]
async fn a_number_that_is_no_address_is_refused_before_the_policy() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let policy: Policy = Arc::new(move |host, _| {
        log.lock().unwrap().push(host.to_owned());
        Route::Peer
    });
    let hub = Hub::new();
    let (at, _server) = socks(&hub, policy).await;
    let _peer = Peer::attach(&hub).await;
    for spelling in [
        "6425673729",
        "0x17f000001",
        "0x100000000",
        "127.0x.0x.1",
        "127.0.0.08",
        "0127.0.0.09",
        "0x.1",
        "127.0.0.08.",
        "256.1.1.1",
        "1.2.3.4.5",
    ] {
        let mut client = send(at, &name(spelling.as_bytes())).await;
        let code = timeout(SOON, reply(&mut client)).await;
        assert_eq!(seen.lock().unwrap().pop(), None, "{spelling}");
        assert_eq!(code, Ok(1), "{spelling}");
    }
}

#[tokio::test]
async fn an_address_with_a_zone_or_a_name_with_an_empty_end_is_refused() {
    let (at, _server) = socks(&Hub::new(), Arc::new(|_, _| Route::Reject)).await;
    for bad in [
        &b"::1%lo0"[..],
        b"fe80::1%1",
        b"::ffff:127.0.0.1%lo",
        b"[::1%1]",
        b"[127.0.0.1",
        b"corp.example..",
        b"127.0.0.1:80",
    ] {
        let code = reply(&mut send(at, &name(bad)).await).await;
        assert_eq!(code, 1, "{bad:?}");
    }
}

#[tokio::test]
async fn a_client_that_insists_on_a_login_is_refused() {
    let (at, _server) = socks(&Hub::new(), peer_only()).await;
    for greeting in [&[5, 1, 2][..], &[5, 0]] {
        let mut client = send(at, greeting).await;
        let mut answer = [0u8; 2];
        client.read_exact(&mut answer).await.unwrap();
        assert_eq!(answer, [5, 0xff]);
        assert!(closed(&mut client).await);
    }
}

#[tokio::test]
async fn bind_and_udp_associate_are_refused() {
    let (at, _server) = socks(&Hub::new(), direct()).await;
    for command in [2, 3] {
        let mut bytes = request(1, &[127, 0, 0, 1], 80);
        bytes[4] = command;
        assert_eq!(reply(&mut send(at, &bytes).await).await, 7);
    }
}
