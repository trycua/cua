// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Clients that stop reading. One that is still there is never cut for it: it
//! keeps its one place in the stream budget, of which no account can take all.
//! What the relay holds for one that is gone, or whose stream is cut, is given
//! back, also when neither side takes anything more.

use std::convert::Infallible;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use cua_relay::client::JoinConfig;
use cua_relay::mux;
use cua_relay::server::{Relay, RelayConfig};
use cua_relay::ws::WsIo;
use futures_util::AsyncWriteExt as _;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt as _, Empty, StreamBody};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_util::sync::CancellationToken;

const TOKEN: &str = "static-registration-token";
/// How soon idle clients are probed here. Clients that are kept are kept for
/// several times that.
const KEEPALIVE: Duration = Duration::from_secs(1);
const CHUNK: usize = 16 * 1024;
const LARGE: usize = 24 << 20;

type Body = UnsyncBoxBody<Bytes, Infallible>;
type Tunnel = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

/// `chunks` pieces of data, counted in `sent` as they are taken.
fn data(chunks: usize, sent: Arc<AtomicU64>) -> Body {
    let chunks = futures_util::stream::iter((0..chunks).map(move |_| {
        sent.fetch_add(CHUNK as u64, Ordering::Relaxed);
        Ok::<_, Infallible>(http_body::Frame::data(Bytes::from(vec![b'x'; CHUNK])))
    }));
    StreamBody::new(chunks).boxed_unsync()
}

/// A computer's local service. `/endless` sends without end, `/large` a large
/// answer, `/quick` nothing; an upload is never read. An upgrade is answered;
/// then `/late` reads after a while, says how much it was, and ends, and
/// others take nothing. Returns what `/endless` has sent.
async fn backend() -> (std::net::SocketAddr, Arc<AtomicU64>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let sent = Arc::new(AtomicU64::new(0));
    let count = sent.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let sent = count.clone();
            tokio::spawn(async move {
                let mut head = [0; 2048];
                let n = s.peek(&mut head).await.unwrap_or(0);
                let text = String::from_utf8_lossy(&head[..n]).to_ascii_lowercase();
                if text.contains("upgrade: websocket") {
                    let _ = s.read(&mut head).await;
                    let answer = "HTTP/1.1 101 Switching Protocols\r\n\
                                  connection: upgrade\r\nupgrade: websocket\r\n\r\n";
                    let _ = s.write_all(answer.as_bytes()).await;
                    if !text.contains("/late") {
                        return std::future::pending().await;
                    }
                    tokio::time::sleep(KEEPALIVE * 4).await;
                    let mut all = Vec::new();
                    let _ = s.read_to_end(&mut all).await;
                    let _ = s.write_all(all.len().to_string().as_bytes()).await;
                    return;
                }
                let service = hyper::service::service_fn(
                    move |request: http::Request<hyper::body::Incoming>| {
                        let sent = sent.clone();
                        async move {
                            if request.method() == "POST" {
                                let _unread = request;
                                std::future::pending::<()>().await;
                                unreachable!();
                            }
                            let chunks = match request.uri().path() {
                                "/endless" => usize::MAX,
                                "/large" => return Ok(answer(LARGE / CHUNK, Arc::default())),
                                _ => 0,
                            };
                            Ok::<_, Infallible>(answer(chunks, sent))
                        }
                    },
                );
                let _ = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(s), service)
                    .await;
            });
        }
    });
    (addr, sent)
}

fn answer(chunks: usize, sent: Arc<AtomicU64>) -> http::Response<Body> {
    http::Response::new(data(chunks, sent))
}

struct Setup {
    relay: Relay,
    host: String,
    id: String,
    local: std::net::SocketAddr,
    sent: Arc<AtomicU64>,
    computer: CancellationToken,
}

impl Drop for Setup {
    fn drop(&mut self) {
        self.computer.cancel();
    }
}

/// A relay with a computer on it.
async fn setup() -> Setup {
    setup_with(RelayConfig::default().max_global_streams).await
}

async fn setup_with(max_global_streams: u64) -> Setup {
    let relay = Relay::new(RelayConfig {
        tokens: vec![TOKEN.into()],
        require_client_credentials: false,
        client_keepalive: KEEPALIVE,
        max_global_streams,
        ..RelayConfig::default()
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let serving = relay.clone();
    tokio::spawn(async move {
        let _ = serving.serve(listener, std::future::pending()).await;
    });
    let (local, sent) = backend().await;
    let mut s = Setup {
        relay,
        host,
        id: String::new(),
        local,
        sent,
        computer: CancellationToken::new(),
    };
    s.id = s.join().await;
    s
}

impl Setup {
    /// Connects a computer, until `computer` is cancelled.
    async fn join(&self) -> String {
        let id = format!("stall{}", uuid::Uuid::new_v4().simple());
        let url = format!("ws://{}", self.host);
        let join = JoinConfig::new(url, TOKEN.into(), id.clone(), self.local);
        tokio::spawn(cua_relay::client::run(join, self.computer.clone()));
        self.wait("computer", async || self.relay.machine_ids().contains(&id))
            .await;
        id
    }

    /// Connects a computer that does nothing by itself.
    async fn join_by_hand(&self) -> (String, Tunnel) {
        let id = format!("hand{}", uuid::Uuid::new_v4().simple());
        let url = format!("ws://{}{}", self.host, cua_relay::CONNECT_PATH);
        let mut request = url.into_client_request().unwrap();
        let headers = request.headers_mut();
        let bearer = format!("Bearer {TOKEN}").parse().unwrap();
        headers.insert("authorization", bearer);
        headers.insert(cua_relay::MACHINE_ID_HEADER, id.parse().unwrap());
        let (socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        (id, socket)
    }

    fn joined(&self) -> bool {
        self.relay.machine_ids().contains(&self.id)
    }

    async fn wait(&self, what: &str, mut ok: impl AsyncFnMut() -> bool) {
        let begun = Instant::now();
        while !ok().await {
            assert!(begun.elapsed() < Duration::from_secs(20), "no {what}");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn metric(&self, name: &str) -> u64 {
        let url = format!("http://{}/metrics", self.host);
        let text = reqwest::get(url).await.unwrap().text().await.unwrap();
        text.lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix(' ')?.trim().parse().ok())
            .unwrap_or_else(|| panic!("{name} missing from /metrics"))
    }

    async fn streams(&self) -> u64 {
        self.metric("cua_relay_client_streams").await
    }

    /// An HTTP/1.1 request by hand.
    async fn open(&self, method: &str, path: &str, headers: &str) -> TcpStream {
        self.open_at(&self.id, method, path, headers).await
    }

    async fn open_at(&self, id: &str, method: &str, path: &str, headers: &str) -> TcpStream {
        let mut s = TcpStream::connect(&self.host).await.unwrap();
        let host = &self.host;
        let head = format!("{method} /m/{id}{path} HTTP/1.1\r\nhost: {host}\r\n{headers}\r\n");
        s.write_all(head.as_bytes()).await.unwrap();
        s
    }

    async fn http2(&self) -> hyper::client::conn::http2::SendRequest<Body> {
        let io = TokioIo::new(TcpStream::connect(&self.host).await.unwrap());
        let (send, conn) = hyper::client::conn::http2::handshake(TokioExecutor::new(), io)
            .await
            .unwrap();
        tokio::spawn(conn);
        send
    }

    fn request(&self, method: &str, path: &str, body: Body) -> http::Request<Body> {
        http::Request::builder()
            .method(method)
            .uri(format!("http://{}/m/{}{path}", self.host, self.id))
            .body(body)
            .unwrap()
    }
}

fn empty() -> Body {
    Empty::new().boxed_unsync()
}

const UPGRADE: &str = "connection: upgrade\r\nupgrade: websocket\r\n";

/// Reads the head of an answer to a request by hand.
async fn head(s: &mut TcpStream) -> String {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(s.read_u8().await.unwrap());
    }
    String::from_utf8(head).unwrap()
}

/// Writes `piece` until nothing more fits anywhere. The bytes it took.
async fn fill(s: &mut TcpStream, piece: &[u8]) -> usize {
    let mut took = 0;
    let (mut rest, pause) = (piece, Duration::from_millis(500));
    while let Ok(n) = tokio::time::timeout(pause, s.write(rest)).await {
        let n = n.unwrap();
        took += n;
        rest = if n == rest.len() { piece } else { &rest[n..] };
    }
    took
}

/// Closes the connection with a reset. An ordinary close says so only behind
/// what was sent before it, and takes the system about a minute to confirm.
fn reset(s: TcpStream) {
    socket2::SockRef::from(&s)
        .set_linger(Some(Duration::ZERO))
        .unwrap();
}

/// The relay stops reading from a client whose computer takes nothing, so it
/// does not read that the client has gone either.
#[tokio::test]
async fn an_abandoned_upload_is_let_go_of_though_its_computer_stays() {
    let s = setup().await;
    let chunked = "transfer-encoding: chunked\r\n";
    let mut client = s.open("POST", "/upload", chunked).await;
    let mut piece = format!("{CHUNK:x}\r\n").into_bytes();
    piece.extend_from_slice(&[b'x'; CHUNK]);
    piece.extend_from_slice(b"\r\n");
    fill(&mut client, &piece).await;
    assert_eq!(s.streams().await, 1);
    reset(client);
    s.wait("end of the stream", async || s.streams().await == 0)
        .await;
    assert!(s.joined(), "the computer stays");
}

/// The same once the connection is upgraded.
#[tokio::test]
async fn an_abandoned_websocket_is_let_go_of_though_its_computer_stays() {
    let s = setup().await;
    let mut client = s.open("GET", "/deaf", UPGRADE).await;
    assert!(head(&mut client).await.contains(" 101 "));
    fill(&mut client, &[b'x'; CHUNK]).await;
    assert_eq!(s.streams().await, 1);
    reset(client);
    s.wait("end of the stream", async || s.streams().await == 0)
        .await;
    assert!(s.joined(), "the computer stays");
}

/// The upgrade is complete for the relay once the client has taken the answer
/// to it. This one does not, and stays when its computer leaves.
#[tokio::test]
async fn an_upgrade_nobody_takes_ends_with_its_computer() {
    let s = setup().await;
    // No room for the answer.
    let (mut client, relay) = tokio::io::duplex(16);
    let service = hyper_util::service::TowerToHyperService::new(s.relay.router());
    tokio::spawn(async move {
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(TokioIo::new(relay), service)
            .with_upgrades()
            .await;
    });
    let (id, host) = (&s.id, &s.host);
    let request = format!("GET /m/{id}/deaf HTTP/1.1\r\nhost: {host}\r\n{UPGRADE}\r\n");
    client.write_all(request.as_bytes()).await.unwrap();
    let mut begin = [0; 12];
    client.read_exact(&mut begin).await.unwrap();
    assert_eq!(&begin, b"HTTP/1.1 101");
    tokio::time::sleep(KEEPALIVE / 4).await;
    assert_eq!(s.streams().await, 1);
    s.computer.cancel();
    s.wait("end of the stream", async || s.streams().await == 0)
        .await;
}

/// It has said all it had to say, and waits for the answer. Its computer
/// takes its time to read it.
#[tokio::test]
async fn a_websocket_client_that_stopped_sending_gets_its_answer() {
    let s = setup().await;
    let mut client = s.open("GET", "/late", UPGRADE).await;
    assert!(head(&mut client).await.contains(" 101 "));
    let sent = fill(&mut client, &[b'x'; CHUNK]).await;
    client.shutdown().await.unwrap();
    let mut answer = String::new();
    client.read_to_string(&mut answer).await.unwrap();
    assert_eq!(answer, sent.to_string());
}

/// Not one byte moves for several probes, and then it reads on.
#[tokio::test]
async fn a_client_that_pauses_gets_a_large_answer_whole() {
    let s = setup().await;
    for h2 in [false, true] {
        let response = if h2 {
            let request = s.request("GET", "/large", empty());
            s.http2().await.send_request(request).await.unwrap()
        } else {
            let io = TokioIo::new(TcpStream::connect(&s.host).await.unwrap());
            let (mut send, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
            tokio::spawn(conn);
            let mut request = s.request("GET", "/large", empty());
            *request.uri_mut() = format!("/m/{}/large", s.id).parse().unwrap();
            let host = s.host.parse().unwrap();
            request.headers_mut().insert("host", host);
            send.send_request(request).await.unwrap()
        };
        let mut body = response.into_body();
        let mut got = 0;
        let mut paused = false;
        while let Some(frame) = body.frame().await {
            got += frame.expect("not cut").into_data().unwrap().len();
            if !paused && got > LARGE / 3 {
                paused = true;
                tokio::time::sleep(KEEPALIVE * 4).await;
            }
        }
        assert_eq!(got, LARGE);
    }
}

/// An HTTP/2 client (a proxy, a browser) reads one response and not another.
/// That one is counted for as long as it is held, and holds little.
#[tokio::test]
async fn an_unread_response_keeps_its_place_until_its_client_gives_it_up() {
    let s = setup().await;
    let mut client = s.http2().await;
    let unread = client
        .send_request(s.request("GET", "/endless", empty()))
        .await
        .unwrap();
    s.wait("stream", async || s.streams().await == 1).await;
    tokio::time::sleep(KEEPALIVE * 4).await;
    // What the computer could send is what everybody on the way buffers.
    let sent = s.sent.load(Ordering::Relaxed);
    assert!(sent < 12 << 20, "{sent} bytes taken for nobody");
    assert_eq!(s.streams().await, 1);

    // Others are served meanwhile, on the same connection too.
    let mut other = s.http2().await;
    for client in [&mut client, &mut other] {
        let large = client
            .send_request(s.request("GET", "/large", empty()))
            .await
            .unwrap();
        let got = large.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(got.len(), LARGE);
    }
    s.wait("end of the others", async || s.streams().await == 1)
        .await;

    // Never read a byte of.
    drop(unread);
    s.wait("end of the stream", async || s.streams().await == 0)
        .await;
}

/// An HTTP/2 connection by hand, which sees every frame, and whose streams
/// have no room for a byte of data.
struct Frames(TcpStream);

impl Frames {
    const DATA: u8 = 0;
    const HEADERS: u8 = 1;
    const RST_STREAM: u8 = 3;
    const SETTINGS: u8 = 4;
    const PING: u8 = 6;

    async fn connect(host: &str) -> Self {
        let mut s = Self(TcpStream::connect(host).await.unwrap());
        let preface = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
        s.0.write_all(preface).await.unwrap();
        // SETTINGS_INITIAL_WINDOW_SIZE: 0
        s.send(Self::SETTINGS, 0, 0, &[0, 4, 0, 0, 0, 0]).await;
        s
    }

    async fn send(&mut self, kind: u8, flags: u8, stream: u32, payload: &[u8]) {
        let mut frame = (payload.len() as u32).to_be_bytes()[1..].to_vec();
        frame.extend([kind, flags]);
        frame.extend(stream.to_be_bytes());
        frame.extend(payload);
        self.0.write_all(&frame).await.unwrap();
    }

    async fn get(&mut self, host: &str, path: &str) {
        // :method GET, :scheme http, then :path and :authority in plain.
        let mut headers = vec![0x82, 0x86];
        for (name, value) in [(0x04, path), (0x01, host)] {
            headers.extend([name, u8::try_from(value.len()).unwrap()]);
            headers.extend(value.as_bytes());
        }
        const END_STREAM_AND_HEADERS: u8 = 0x5;
        self.send(Self::HEADERS, END_STREAM_AND_HEADERS, 1, &headers)
            .await;
    }

    /// The next frame of `kind`, and that no data came before it.
    async fn next(&mut self, kind: u8) -> (u32, Vec<u8>) {
        let next = async {
            loop {
                let mut head = [0; 9];
                self.0.read_exact(&mut head).await.expect("a frame");
                let len = u32::from_be_bytes([0, head[0], head[1], head[2]]);
                let mut payload = vec![0; len as usize];
                self.0.read_exact(&mut payload).await.unwrap();
                assert!(head[3] != Self::DATA || len == 0, "no room for data");
                if head[3] == kind {
                    let stream = u32::from_be_bytes(head[5..].try_into().unwrap());
                    return (stream, payload);
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(20), next)
            .await
            .expect("the frame in time")
    }
}

/// Its client takes nothing, so hyper does not ask the body for more, and the
/// body cannot say that it is over.
#[tokio::test]
async fn a_cut_response_ends_though_its_client_takes_nothing() {
    let s = setup().await;
    let mut h2 = Frames::connect(&s.host).await;
    let path = format!("/m/{}/endless", s.id);
    h2.get(&s.host, &path).await;
    assert_eq!(h2.next(Frames::HEADERS).await.0, 1, "an answer");
    let mut h1 = s.open("GET", "/endless", "").await;
    assert!(head(&mut h1).await.contains(" 200 "));
    assert_eq!(s.streams().await, 2);
    // Until nothing more fits on the way to them.
    tokio::time::sleep(KEEPALIVE).await;

    s.computer.cancel();
    assert_eq!(h2.next(Frames::RST_STREAM).await.0, 1, "told that it ended");
    s.wait("end of the streams", async || s.streams().await == 0)
        .await;
    // Only the stream ended: the connection is as good as before.
    h2.send(Frames::PING, 0, 0, b"12345678").await;
    assert_eq!(h2.next(Frames::PING).await.1, b"12345678");
}

#[tokio::test]
async fn an_http2_client_is_told_how_many_requests_it_may_have_open() {
    let s = setup().await;
    let mut h2 = Frames::connect(&s.host).await;
    let (_, settings) = h2.next(Frames::SETTINGS).await;
    let most = settings
        .chunks(6)
        .find(|setting| setting[..2] == [0, 3])
        .map(|setting| u32::from_be_bytes(setting[2..].try_into().unwrap()));
    assert_eq!(most, Some(256));
}

/// Half of the places, and its share of the other half, are all one account
/// gets. A computer of the operator's own stands for one.
#[tokio::test]
async fn one_account_cannot_keep_the_others_from_opening_streams() {
    let s = setup_with(32).await;
    let other = s.join().await;
    let mut held = Vec::new();
    let refused = loop {
        let mut client = s.open("GET", "/endless", "").await;
        let answer = head(&mut client).await;
        if !answer.contains(" 200 ") {
            break answer;
        }
        held.push(client);
    };
    assert!(refused.contains(" 503 "), "{refused}");
    assert!(refused.to_lowercase().contains("retry-after"), "{refused}");
    assert_eq!(held.len(), 16);
    for _ in 0..8 {
        let mut client = s.open_at(&other, "GET", "/endless", "").await;
        assert!(head(&mut client).await.contains(" 200 "));
        held.push(client);
    }
}

/// An HTTP/2 upload may fill a larger window than anything else, and takes
/// that much of the budget until it is done. Its computer reads nothing of it.
#[tokio::test]
async fn an_unfinished_upload_takes_more_of_the_stream_budget() {
    let s = setup().await;
    let mut client = s.http2().await;
    let upload = s.request("POST", "/upload", data(usize::MAX, Arc::default()));
    let upload = tokio::spawn(client.send_request(upload));
    let used = async || s.metric("cua_relay_client_streams_budget_used").await;
    s.wait("upload", async || used().await == 3).await;
    tokio::time::sleep(KEEPALIVE * 4).await;
    assert_eq!(s.streams().await, 1);
    upload.abort();
    s.wait("end of the upload", async || used().await == 0)
        .await;
    assert_eq!(s.streams().await, 0);
}

/// A computer whose network pauses, while the relay has no room left: what
/// waits for it is not a reason to end its tunnel, and every stream in it.
#[tokio::test]
async fn a_computer_that_reads_nothing_for_a_while_keeps_its_tunnel() {
    let s = setup_with(8).await;
    let (id, _paused) = s.join_by_hand().await;
    let mut uploads = Vec::new();
    for _ in 0..8 {
        let length = format!("content-length: {LARGE}\r\n");
        let mut upload = s.open_at(&id, "POST", "/upload", &length).await;
        fill(&mut upload, &[b'x'; CHUNK]).await;
        uploads.push(upload);
    }
    assert_eq!(s.streams().await, 8);
    tokio::time::sleep(KEEPALIVE * 4).await;
    assert!(s.relay.machine_ids().contains(&id), "the tunnel stays");
    assert_eq!(s.streams().await, 8);
}

/// Waiting is not stalling: nothing is there to move.
#[tokio::test]
async fn a_client_waiting_for_an_answer_is_kept() {
    let s = setup().await;
    let one = s.open("POST", "/wait", "content-length: 2\r\n").await;
    let mut one = one;
    one.write_all(b"ok").await.unwrap();
    let mut two = s.http2().await;
    let body = data(1, Arc::default());
    let two = tokio::spawn(two.send_request(s.request("POST", "/wait", body)));
    s.wait("streams", async || s.streams().await == 2).await;
    tokio::time::sleep(KEEPALIVE * 4).await;
    assert_eq!(s.streams().await, 2);
    assert!(!two.is_finished());
}

/// No stream budget counts the streams a computer opens, and each may hold a
/// whole window.
#[tokio::test]
async fn a_computer_cannot_hold_streams_open_with_heartbeats() {
    let s = setup().await;
    let (id, socket) = s.join_by_hand().await;
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let (handle, _driver) = mux::spawn(
        WsIo::new(socket),
        yamux::Mode::Server,
        tx,
        mux::MAX_STREAMS,
        mux::DEFAULT_WINDOW_BYTES,
    );
    const OPENED: usize = 40;
    let mut streams = Vec::new();
    for _ in 0..OPENED {
        let mut stream = handle.open().await.unwrap();
        // Opens it, and never sends the byte of a heartbeat.
        assert_eq!(stream.write(&[]).await.unwrap(), 0);
        streams.push(stream);
    }
    let mut refused = 0;
    for stream in &mut streams {
        let mut byte = [0];
        let read = futures_util::AsyncReadExt::read(stream, &mut byte);
        if let Ok(Ok(0)) = tokio::time::timeout(Duration::from_millis(100), read).await {
            refused += 1;
        }
    }
    assert_eq!(refused, OPENED - 8, "the rest were ended at once");
    assert!(s.relay.machine_ids().contains(&id), "the tunnel stays");
}
