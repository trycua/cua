// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Reverse-SOCKS egress ("hotspot") for cua-spacesd.
//!
//! A SOCKS5 listener on guest loopback relays each outbound connection over a
//! single message channel (a WebSocket in practice) to a *peer* that performs
//! the real egress from its own network. The WebSocket itself is served and
//! authenticated by cua-spacesd (`/hotspot`, ticket-authenticated); this
//! crate has no network listener of its own besides the loopback SOCKS port.
//!
//! The wire protocol (one tunnel frame per binary message, see [`frame`])
//! and the peer side ([`peer::serve_egress`], used by the SDK and tests) live
//! in the shared `cua-hotspot` crate in libs/cua; this crate is only the
//! listener (the SOCKS server and its [`Hub`]).

use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio::task::JoinSet;
use tokio::time::{timeout, timeout_at, Instant};

pub use cua_hotspot::{frame, peer, Frame};
use cua_hotspot::{CHANNEL_DEPTH, READ_CHUNK};

/// Open connections per listener. Further clients wait in the listen backlog.
const MAX_CONNECTIONS: usize = 1024;
/// How long a client may take to send its whole SOCKS request.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a target may take to be connected, directly or by the peer.
const OPEN_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a client may take over one message while the peer's messages wait
/// for it, before its connection is closed. All connections share the peer's
/// channel, so they wait too.
const STALL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a relayed connection whose client is done sending still takes
/// what the peer had sent.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a direct connection that one side has closed may move no data.
const HALF_CLOSED_IDLE: Duration = Duration::from_secs(5 * 60);
/// The pause after an `accept` that failed for want of a resource.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

/// Where a SOCKS `CONNECT` goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// Through the connected peer (refused when no peer is connected).
    Peer,
    /// Directly from this host (bypass list).
    Direct,
    /// Refuse.
    Reject,
}

/// Routing policy for SOCKS requests. An address comes in its canonical form
/// (an IPv4-mapped IPv6 address as its IPv4 address, and so do `127.1` and
/// `0x7f000001`) and a name in lower case without its trailing dot, so no
/// spelling gets around a rule.
pub type Policy = Arc<dyn Fn(&str, u16) -> Route + Send + Sync>;

/// Policy sending everything through the peer.
pub fn peer_only() -> Policy {
    Arc::new(|_, _| Route::Peer)
}

/// Counters of one hub.
#[derive(Debug, Default)]
pub struct Stats {
    /// Open relayed connections.
    pub active_connections: AtomicU32,
    /// Bytes sent from the guest through the peer.
    pub bytes_out: AtomicU64,
    /// Bytes received into the guest through the peer.
    pub bytes_in: AtomicU64,
}

enum StreamMsg {
    OpenOk,
    OpenErr,
    Data(Vec<u8>),
    Close,
}

/// When a client was given the message it is taking now, or took its last one.
#[derive(Clone)]
struct Progress(Arc<Mutex<Instant>>);

impl Progress {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }

    fn made(&self) {
        *self.0.lock().expect("progress") = Instant::now();
    }

    fn deadline(&self) -> Instant {
        *self.0.lock().expect("progress") + STALL_TIMEOUT
    }
}

/// Where the peer's messages for one stream go.
#[derive(Clone)]
struct Inbox {
    messages: mpsc::Sender<StreamMsg>,
    progress: Progress,
}

impl Inbox {
    /// Queues `msg`, waiting for room. False once the client has taken
    /// [`STALL_TIMEOUT`] over one message.
    async fn queue(&self, msg: StreamMsg) -> bool {
        // Nothing is queued: the client is not behind.
        if self.messages.capacity() == self.messages.max_capacity() {
            self.progress.made();
        }
        let queued = self.messages.send(msg);
        tokio::pin!(queued);
        // The clock runs from the message the client is on, not from this
        // call: clients that stall together are found out together.
        loop {
            let deadline = self.progress.deadline();
            if timeout_at(deadline, &mut queued).await.is_ok() {
                return true;
            }
            if self.progress.deadline() == deadline {
                return false;
            }
        }
    }
}

/// A new stream, as its connection sees it.
struct Registered {
    id: u32,
    messages: mpsc::Receiver<StreamMsg>,
    progress: Progress,
    reset: oneshot::Receiver<()>,
}

/// The hub's end of one stream.
struct StreamEntry {
    inbox: Inbox,
    /// Ends the stream at once, whatever it still holds.
    reset: oneshot::Sender<()>,
}

struct Tunnel {
    to_peer: mpsc::Sender<Frame>,
    /// `None` once the peer is detached.
    streams: Mutex<Option<HashMap<u32, StreamEntry>>>,
    next_stream: AtomicU32,
}

impl Tunnel {
    /// Adds a stream. After the peer is detached its receivers are closed.
    fn register(&self) -> Registered {
        let (messages, rx) = mpsc::channel(CHANNEL_DEPTH);
        let progress = Progress::new();
        let inbox = Inbox {
            messages,
            progress: progress.clone(),
        };
        let (reset, on_reset) = oneshot::channel();
        let mut streams = self.streams.lock().expect("streams");
        let mut id = self.next_stream.fetch_add(1, Ordering::Relaxed);
        if let Some(streams) = streams.as_mut() {
            // Ids wrap around: never take one that is still in use.
            while streams.contains_key(&id) {
                id = self.next_stream.fetch_add(1, Ordering::Relaxed);
            }
            streams.insert(id, StreamEntry { inbox, reset });
        }
        Registered {
            id,
            messages: rx,
            progress,
            reset: on_reset,
        }
    }

    fn remove(&self, id: u32) -> Option<StreamEntry> {
        self.streams.lock().expect("streams").as_mut()?.remove(&id)
    }

    fn inbox(&self, id: u32) -> Option<Inbox> {
        self.streams
            .lock()
            .expect("streams")
            .as_ref()?
            .get(&id)
            .map(|entry| entry.inbox.clone())
    }
}

/// A stream this side opened. Dropping it, also when its task is aborted,
/// forgets it and tells the peer to let go of the target.
struct OpenStream {
    tunnel: Arc<Tunnel>,
    id: u32,
    close_sent: bool,
}

impl OpenStream {
    async fn close(&mut self) {
        let close = Frame::Close { stream: self.id };
        if self.tunnel.to_peer.send(close).await.is_ok() {
            self.close_sent = true;
        }
    }
}

impl Drop for OpenStream {
    fn drop(&mut self) {
        self.tunnel.remove(self.id);
        if self.close_sent {
            return;
        }
        let close = Frame::Close { stream: self.id };
        if let Err(mpsc::error::TrySendError::Full(close)) = self.tunnel.to_peer.try_send(close) {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let to_peer = self.tunnel.to_peer.clone();
                runtime.spawn(async move {
                    let _ = to_peer.send(close).await;
                });
            }
        }
    }
}

/// Counts an open relayed connection.
struct Active(Arc<Stats>);

impl Active {
    fn new(stats: Arc<Stats>) -> Self {
        stats.active_connections.fetch_add(1, Ordering::SeqCst);
        Self(stats)
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        self.0.active_connections.fetch_sub(1, Ordering::SeqCst);
    }
}

/// An attached peer. Dropping it detaches the peer, closes the streams it
/// carries and drops its sink, also when [`Hub::run_peer`] is cancelled.
struct Attached {
    current: Arc<Mutex<Option<Arc<Tunnel>>>>,
    tunnel: Arc<Tunnel>,
    writer: tokio::task::JoinHandle<()>,
}

impl Drop for Attached {
    fn drop(&mut self) {
        {
            let mut current = self.current.lock().expect("hub");
            if current
                .as_ref()
                .is_some_and(|a| Arc::ptr_eq(a, &self.tunnel))
            {
                *current = None;
            }
        }
        *self.tunnel.streams.lock().expect("streams") = None;
        self.writer.abort();
        tracing::info!("hotspot peer detached");
    }
}

/// Holds the current peer (the newest attached peer wins).
#[derive(Clone, Default)]
pub struct Hub {
    current: Arc<Mutex<Option<Arc<Tunnel>>>>,
    stats: Arc<Stats>,
}

impl Hub {
    /// Creates an empty hub.
    pub fn new() -> Self {
        Self::default()
    }

    /// True while a peer is attached.
    pub fn is_connected(&self) -> bool {
        self.current.lock().expect("hub").is_some()
    }

    /// Counters.
    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    fn tunnel(&self) -> Option<Arc<Tunnel>> {
        self.current.lock().expect("hub").clone()
    }

    /// Serves one attached peer until its channel closes in either
    /// direction. `source` yields binary messages from the peer; `sink`
    /// sends binary messages to it.
    /// Dropping the future detaches the peer too.
    pub async fn run_peer<S, K>(&self, mut source: S, mut sink: K)
    where
        S: Stream<Item = Vec<u8>> + Unpin + Send,
        K: Sink<Vec<u8>> + Unpin + Send + 'static,
    {
        let (to_peer, mut peer_rx) = mpsc::channel::<Frame>(CHANNEL_DEPTH);
        let tunnel = Arc::new(Tunnel {
            to_peer,
            streams: Mutex::new(Some(HashMap::new())),
            next_stream: AtomicU32::new(1),
        });
        *self.current.lock().expect("hub") = Some(tunnel.clone());
        tracing::info!("hotspot peer attached");
        let writer = tokio::spawn(async move {
            while let Some(frame) = peer_rx.recv().await {
                if sink.send(frame.encode()).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        });
        let mut attached = Attached {
            current: self.current.clone(),
            tunnel,
            writer,
        };
        let tunnel = attached.tunnel.clone();
        let read = async {
            while let Some(message) = source.next().await {
                let Ok(frame) = Frame::decode(&message) else {
                    continue;
                };
                let (stream, msg) = match frame {
                    Frame::OpenOk { stream } => (stream, StreamMsg::OpenOk),
                    Frame::OpenErr { stream, .. } => (stream, StreamMsg::OpenErr),
                    Frame::Data { stream, bytes } => (stream, StreamMsg::Data(bytes)),
                    Frame::Close { stream } => (stream, StreamMsg::Close),
                    Frame::Open { .. } => continue,
                };
                let Some(inbox) = tunnel.inbox(stream) else {
                    continue;
                };
                // Backpressure instead of dropping data for a slow client,
                // but one that takes nothing must not hold all the others.
                if !inbox.queue(msg).await {
                    if let Some(entry) = tunnel.remove(stream) {
                        tracing::debug!(stream, "closing a connection whose client does not read");
                        let _ = entry.reset.send(());
                    }
                }
            }
        };
        tokio::select! {
            _ = read => {}
            // Nothing reaches the peer any more.
            _ = &mut attached.writer => {}
        }
    }
}

/// A listener of [`serve_clients`].
trait Listen {
    type Client: Send + 'static;
    fn accept(&self) -> impl Future<Output = std::io::Result<Self::Client>> + Send;
}

impl Listen for TcpListener {
    type Client = TcpStream;
    async fn accept(&self) -> std::io::Result<TcpStream> {
        Ok(TcpListener::accept(self).await?.0)
    }
}

#[cfg(unix)]
impl Listen for tokio::net::UnixListener {
    type Client = tokio::net::UnixStream;
    async fn accept(&self) -> std::io::Result<tokio::net::UnixStream> {
        Ok(tokio::net::UnixListener::accept(self).await?.0)
    }
}

/// Whether `error` says that the listener itself is gone. Any other error is
/// about one connection or a resource that comes back.
fn listener_is_gone(error: &std::io::Error) -> bool {
    // EBADF, WSAEBADF and WSAENOTSOCK have no `ErrorKind`.
    error.kind() == std::io::ErrorKind::InvalidInput
        || matches!(error.raw_os_error(), Some(9 | 10009 | 10038))
}

async fn accept<L: Listen>(listener: &L) -> std::io::Result<L::Client> {
    use std::io::ErrorKind::{ConnectionAborted, ConnectionReset, Interrupted};
    let mut warned = false;
    loop {
        let error = match listener.accept().await {
            Ok(client) => return Ok(client),
            Err(error) => error,
        };
        if listener_is_gone(&error) {
            return Err(error);
        }
        if matches!(
            error.kind(),
            ConnectionAborted | ConnectionReset | Interrupted
        ) {
            continue;
        }
        // Out of file descriptors or memory, for example.
        if !warned {
            tracing::warn!(%error, "cannot accept a connection; retrying");
            warned = true;
        }
        tokio::time::sleep(ACCEPT_RETRY).await;
    }
}

/// Runs `serve` for every client of `listener`, [`MAX_CONNECTIONS`] at a
/// time, until the listener is gone. Dropping the future ends the
/// connections too.
async fn serve_clients<L, F, Fut>(listener: L, serve: F) -> std::io::Result<()>
where
    L: Listen,
    F: Fn(L::Client) -> Fut,
    Fut: Future<Output = std::io::Result<()>> + Send + 'static,
{
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let mut connections = JoinSet::new();
    loop {
        let slot = slots.clone().acquire_owned().await.expect("never closed");
        let connection = serve(accept(&listener).await?);
        while connections.try_join_next().is_some() {}
        connections.spawn(async move {
            let _slot = slot;
            if let Err(error) = connection.await {
                tracing::debug!(%error, "connection ended");
            }
        });
    }
}

/// Accepts SOCKS5 clients on `listener` until it fails. Dropping the future
/// closes their connections.
pub async fn serve_socks(listener: TcpListener, hub: Hub, policy: Policy) -> std::io::Result<()> {
    serve_clients(listener, |client| {
        handle_socks(client, hub.clone(), policy.clone())
    })
    .await
}

async fn handle_socks(mut client: TcpStream, hub: Hub, policy: Policy) -> std::io::Result<()> {
    let Some((host, port)) = timeout(HANDSHAKE_TIMEOUT, read_request(&mut client)).await?? else {
        return Ok(());
    };
    let name = host.strip_suffix('.').unwrap_or(&host).to_ascii_lowercase();
    match policy(&name, port) {
        Route::Reject => write_socks_reply(&mut client, 0x02).await,
        Route::Direct => fulfill_direct(client, connect(&host, port)).await,
        Route::Peer => match hub.tunnel() {
            Some(tunnel) => relay(client, tunnel, hub.stats.clone(), host, port, true).await,
            // Never fall back to direct egress: the point of the hotspot is
            // that traffic leaves through the peer.
            None => write_socks_reply(&mut client, 0x03).await,
        },
    }
}

/// Reads the greeting and the `CONNECT` request: its host and port, or
/// `None` once it was answered with a refusal.
async fn read_request(client: &mut TcpStream) -> std::io::Result<Option<(String, u16)>> {
    let mut head = [0u8; 2];
    client.read_exact(&mut head).await?;
    if head[0] != 0x05 {
        return Ok(None);
    }
    let mut methods = vec![0u8; head[1] as usize];
    client.read_exact(&mut methods).await?;
    if !methods.contains(&0x00) {
        client.write_all(&[0x05, 0xff]).await?;
        return Ok(None);
    }
    client.write_all(&[0x05, 0x00]).await?;

    let mut req = [0u8; 4];
    client.read_exact(&mut req).await?;
    if req[0] != 0x05 {
        return Ok(None);
    }
    let host = match req[3] {
        0x01 => {
            let mut a = [0u8; 4];
            client.read_exact(&mut a).await?;
            Some(IpAddr::from(a).to_string())
        }
        0x03 => {
            let mut len = [0u8; 1];
            client.read_exact(&mut len).await?;
            let mut name = vec![0u8; len[0] as usize];
            client.read_exact(&mut name).await?;
            host_name(name)
        }
        0x04 => {
            let mut a = [0u8; 16];
            client.read_exact(&mut a).await?;
            Some(IpAddr::from(a).to_canonical().to_string())
        }
        _ => {
            write_socks_reply(client, 0x08).await?;
            return Ok(None);
        }
    };
    let port = client.read_u16().await?;
    if req[1] != 0x01 {
        write_socks_reply(client, 0x07).await?;
        return Ok(None);
    }
    let Some(host) = host else {
        write_socks_reply(client, 0x01).await?;
        return Ok(None);
    };
    Ok(Some((host, port)))
}

/// The host a request names, or `None` when it cannot be one. The peer does
/// not answer an `OPEN` without a host.
fn host_name(name: Vec<u8>) -> Option<String> {
    let name = String::from_utf8(name).ok()?;
    // An address may be written like a name, with its trailing dot.
    let bare = name.strip_suffix('.').unwrap_or(&name);
    let unbracketed = bare.strip_prefix('[').and_then(|n| n.strip_suffix(']'));
    if let Some(ip) = parse_ip(unbracketed.unwrap_or(bare)) {
        return Some(ip.to_canonical().to_string());
    }
    // A resolver takes `::1%lo` for an address too, which no rule about
    // addresses would see.
    let malformed = |c: char| c.is_control() || c.is_whitespace() || "%:[]".contains(c);
    if bare.is_empty() || bare.ends_with('.') || bare.contains(malformed) || ends_in_number(bare) {
        return None;
    }
    Some(name)
}

/// Whether the last label of `name` is a number. No such name exists in DNS,
/// but resolvers differ in what they take for an address (some wrap or cut a
/// number that is too large, or read `08` as 8), so one [`parse_ip`] refused
/// could still reach an address the policy never saw.
fn ends_in_number(name: &str) -> bool {
    let last = name.rsplit('.').next().unwrap_or(name);
    match last.strip_prefix("0x").or(last.strip_prefix("0X")) {
        Some(hex) => hex.bytes().all(|b| b.is_ascii_hexdigit()),
        None => !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit()),
    }
}

/// An IP address in any spelling a resolver takes for one.
fn parse_ip(text: &str) -> Option<IpAddr> {
    text.parse()
        .ok()
        .or_else(|| parse_inet_aton(text).map(IpAddr::V4))
}

/// An IPv4 address the way `inet_aton`, and so `getaddrinfo`, reads it: one to
/// four numbers, decimal, octal (`0`) or hexadecimal (`0x`), of which the last
/// fills all bytes that are left.
fn parse_inet_aton(text: &str) -> Option<Ipv4Addr> {
    let number = |part: &str| {
        let (digits, radix) = match part.strip_prefix("0x").or(part.strip_prefix("0X")) {
            Some(hex) => (hex, 16),
            None if part.len() > 1 && part.starts_with('0') => (&part[1..], 8),
            None => (part, 10),
        };
        // `from_str_radix` takes a sign.
        let plain = digits.bytes().all(|b| b.is_ascii_hexdigit());
        plain.then(|| u32::from_str_radix(digits, radix).ok())?
    };
    let parts: Vec<u32> = text.split('.').map(number).collect::<Option<_>>()?;
    let (last, first) = parts.split_last()?;
    if first.len() > 3 || first.iter().any(|n| *n > 0xff) {
        return None;
    }
    let left = 32 - 8 * first.len() as u32;
    if u64::from(*last) >= 1 << left {
        return None;
    }
    let high = first.iter().fold(0u64, |all, n| all << 8 | u64::from(*n));
    Some(Ipv4Addr::from((high << left) as u32 | last))
}

async fn fulfill_direct(
    mut client: TcpStream,
    connect: impl Future<Output = std::io::Result<TcpStream>>,
) -> std::io::Result<()> {
    match timeout(OPEN_TIMEOUT, connect).await {
        Ok(Ok(target)) => {
            write_socks_reply(&mut client, 0x00).await?;
            relay_direct(client, target).await
        }
        Ok(Err(_)) => write_socks_reply(&mut client, 0x05).await,
        Err(_) => write_socks_reply(&mut client, 0x04).await,
    }
}

/// Connects to the first address of `host` that answers. Keepalive ends the
/// connection when the target vanishes without closing it.
async fn connect(host: &str, port: u16) -> std::io::Result<TcpStream> {
    let mut last = std::io::Error::new(std::io::ErrorKind::NotFound, "no address");
    for addr in tokio::net::lookup_host((host, port)).await? {
        let socket = if addr.is_ipv4() {
            TcpSocket::new_v4()
        } else {
            TcpSocket::new_v6()
        };
        let connected = async {
            let socket = socket?;
            socket.set_keepalive(true)?;
            socket.connect(addr).await
        };
        match connected.await {
            Ok(stream) => return Ok(stream),
            Err(error) => last = error,
        }
    }
    Err(last)
}

/// Copies both ways until both sides are done, or one is and the other
/// moves nothing for [`HALF_CLOSED_IDLE`].
async fn relay_direct(mut client: TcpStream, mut target: TcpStream) -> std::io::Result<()> {
    let moved = AtomicU64::new(0);
    let (client_rx, client_tx) = client.split();
    let (target_rx, target_tx) = target.split();
    let up = pump(client_rx, target_tx, &moved);
    let down = pump(target_rx, client_tx, &moved);
    tokio::pin!(up, down);
    tokio::select! {
        done = &mut up => {
            done?;
            while_moving(down, &moved).await
        }
        done = &mut down => {
            done?;
            while_moving(up, &moved).await
        }
    }
}

async fn pump<R, W>(mut from: R, mut to: W, moved: &AtomicU64) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; READ_CHUNK];
    loop {
        let n = from.read(&mut buf).await?;
        if n == 0 {
            return to.shutdown().await;
        }
        to.write_all(&buf[..n]).await?;
        moved.fetch_add(n as u64, Ordering::Relaxed);
    }
}

async fn while_moving(
    copy: impl Future<Output = std::io::Result<()>>,
    moved: &AtomicU64,
) -> std::io::Result<()> {
    let idle = async {
        loop {
            let before = moved.load(Ordering::Relaxed);
            tokio::time::sleep(HALF_CLOSED_IDLE).await;
            if moved.load(Ordering::Relaxed) == before {
                break;
            }
        }
    };
    tokio::select! {
        done = copy => done,
        _ = idle => Ok(()),
    }
}

/// Relays every connection accepted on `listener` to the peer as a stream
/// to the fixed target `host:port` (no SOCKS handshake): the guest mount of
/// Cua Volume dials its loopback listener, and the peer (the host serving
/// the volume) answers `host`. A connection made while no peer is attached
/// is closed. Dropping the future closes the connections.
pub async fn serve_forward(
    listener: TcpListener,
    hub: Hub,
    host: String,
    port: u16,
) -> std::io::Result<()> {
    serve_clients(listener, |client| {
        forward(client, hub.clone(), host.clone(), port)
    })
    .await
}

/// [`serve_forward`] on a Unix socket: the guest's spawn socket
/// (`/run/cua/spawn.sock`), whose every connection reaches the host's
/// spawn API for this Space. A connection made while no peer is attached is
/// closed.
#[cfg(unix)]
pub async fn serve_forward_unix(
    listener: tokio::net::UnixListener,
    hub: Hub,
    host: String,
    port: u16,
) -> std::io::Result<()> {
    serve_clients(listener, |client| {
        forward(client, hub.clone(), host.clone(), port)
    })
    .await
}

async fn forward<C>(client: C, hub: Hub, host: String, port: u16) -> std::io::Result<()>
where
    C: AsyncRead + AsyncWrite + Unpin,
{
    match hub.tunnel() {
        Some(tunnel) => relay(client, tunnel, hub.stats.clone(), host, port, false).await,
        None => Ok(()),
    }
}

/// One stream through the peer; `socks` writes the SOCKS replies.
async fn relay<C>(
    mut client: C,
    tunnel: Arc<Tunnel>,
    stats: Arc<Stats>,
    host: String,
    port: u16,
    socks: bool,
) -> std::io::Result<()>
where
    C: AsyncRead + AsyncWrite + Unpin,
{
    let Registered {
        id,
        messages: mut from_peer,
        progress,
        mut reset,
    } = tunnel.register();
    let mut stream = OpenStream {
        tunnel: tunnel.clone(),
        id,
        close_sent: false,
    };
    let open = Frame::Open {
        stream: id,
        host,
        port,
    };
    let opened = timeout(OPEN_TIMEOUT, async {
        if tunnel.to_peer.send(open).await.is_err() {
            return 0x03;
        }
        match from_peer.recv().await {
            Some(StreamMsg::OpenOk) => 0x00,
            _ => 0x05,
        }
    });
    let reply = opened.await.unwrap_or(0x04);
    if socks {
        write_socks_reply(&mut client, reply).await?;
    }
    if reply != 0x00 {
        return Ok(());
    }

    let _active = Active::new(stats.clone());
    let (mut reader, mut writer) = tokio::io::split(client);
    // The two directions wait for nothing of each other: a client may write
    // all it has before it reads.
    let up = async {
        let mut buf = vec![0u8; READ_CHUNK];
        loop {
            let n = reader.read(&mut buf).await?;
            if n == 0 {
                return Ok::<_, std::io::Error>(());
            }
            stats.bytes_out.fetch_add(n as u64, Ordering::Relaxed);
            let bytes = buf[..n].to_vec();
            if tunnel
                .to_peer
                .send(Frame::Data { stream: id, bytes })
                .await
                .is_err()
            {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
        }
    };
    let down = async {
        while let Some(msg) = from_peer.recv().await {
            progress.made();
            match msg {
                StreamMsg::Data(bytes) => {
                    stats
                        .bytes_in
                        .fetch_add(bytes.len() as u64, Ordering::Relaxed);
                    writer.write_all(&bytes).await?;
                    progress.made();
                }
                StreamMsg::Close => break,
                StreamMsg::OpenOk | StreamMsg::OpenErr => {}
            }
        }
        Ok::<_, std::io::Error>(())
    };
    tokio::pin!(down);
    let relayed = async {
        tokio::select! {
            done = up => done?,
            done = &mut down => return done,
        }
        // The client is done sending. The protocol has no half-close: the
        // peer ends the stream, and what it sent before still arrives.
        let _ = timeout(DRAIN_TIMEOUT, async {
            stream.close().await;
            down.await
        })
        .await;
        Ok(())
    };
    tokio::select! {
        done = relayed => done,
        Ok(()) = &mut reset => Ok(()),
    }
}

async fn write_socks_reply<C>(client: &mut C, rep: u8) -> std::io::Result<()>
where
    C: AsyncWrite + Unpin,
{
    client
        .write_all(&[0x05, rep, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn echo_server() -> std::net::SocketAddr {
        let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = echo.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = echo.accept().await {
                tokio::spawn(async move {
                    let mut b = [0u8; 1024];
                    loop {
                        match s.read(&mut b).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if s.write_all(&b[..n]).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
            }
        });
        addr
    }

    async fn socks_connect(
        socks: std::net::SocketAddr,
        target: std::net::SocketAddr,
    ) -> (TcpStream, u8) {
        let mut c = TcpStream::connect(socks).await.unwrap();
        c.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut greet = [0u8; 2];
        c.read_exact(&mut greet).await.unwrap();
        let IpAddr::V4(ip) = target.ip() else {
            unreachable!()
        };
        let mut req = vec![0x05, 0x01, 0x00, 0x01];
        req.extend_from_slice(&ip.octets());
        req.extend_from_slice(&target.port().to_be_bytes());
        c.write_all(&req).await.unwrap();
        let mut reply = [0u8; 10];
        c.read_exact(&mut reply).await.unwrap();
        (c, reply[1])
    }

    type Tx = std::pin::Pin<Box<dyn Sink<Vec<u8>, Error = ()> + Send>>;
    type Rx = std::pin::Pin<Box<dyn Stream<Item = Vec<u8>> + Send>>;

    /// An in-memory message channel as (sink, stream).
    fn pipe() -> (Tx, Rx) {
        let (tx, rx) = mpsc::channel::<Vec<u8>>(64);
        let sink = futures_util::sink::unfold(tx, |tx, item: Vec<u8>| async move {
            tx.send(item).await.map_err(|_| ())?;
            Ok::<_, ()>(tx)
        });
        let stream = futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        });
        (Box::pin(sink), Box::pin(stream))
    }

    #[tokio::test]
    async fn round_trips_through_a_peer_and_refuses_without_one() {
        let echo = echo_server().await;
        let hub = Hub::new();
        let socks = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socks_addr = socks.local_addr().unwrap();
        tokio::spawn(serve_socks(socks, hub.clone(), peer_only()));

        // No peer: refused (never silently direct).
        let (_c, rep) = socks_connect(socks_addr, echo).await;
        assert_eq!(rep, 0x03);

        // Wire hub and peer together with in-memory channels.
        let (to_peer_tx, to_peer_rx) = pipe();
        let (to_hub_tx, to_hub_rx) = pipe();
        let hub2 = hub.clone();
        tokio::spawn(async move { hub2.run_peer(to_hub_rx, to_peer_tx).await });
        tokio::spawn(peer::serve_egress(
            to_peer_rx,
            to_hub_tx,
            |h: String, p| async move { TcpStream::connect((h.as_str(), p)).await },
        ));
        for _ in 0..100 {
            if hub.is_connected() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let (mut c, rep) = socks_connect(socks_addr, echo).await;
        assert_eq!(rep, 0x00);
        c.write_all(b"ping").await.unwrap();
        let mut got = [0u8; 4];
        c.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"ping");
        assert_eq!(hub.stats().bytes_out.load(Ordering::SeqCst), 4);
        assert_eq!(hub.stats().bytes_in.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn a_cancelled_peer_is_detached_while_a_stream_does_not_read() {
        let hub = Hub::new();
        let (to_peer_tx, mut to_peer_rx) = pipe();
        let (to_hub, mut from_peer) = mpsc::channel::<Vec<u8>>(CHANNEL_DEPTH + 1);
        let source = futures_util::stream::poll_fn(move |cx| from_peer.poll_recv(cx));
        let mut run = Box::pin(hub.run_peer(source, to_peer_tx));
        assert!(futures_util::poll!(&mut run).is_pending());
        let tunnel = hub.tunnel().expect("attached");
        let Registered {
            id: stalled,
            messages: mut unread,
            ..
        } = tunnel.register();
        let mut idle = tunnel.register().messages;
        // One frame more than the stream holds: the loop waits in its send.
        for _ in 0..=CHANNEL_DEPTH {
            let frame = Frame::Data {
                stream: stalled,
                bytes: vec![0],
            };
            to_hub.send(frame.encode()).await.unwrap();
        }
        while to_hub.capacity() != to_hub.max_capacity() {
            assert!(futures_util::poll!(&mut run).is_pending());
            tokio::task::yield_now().await;
        }
        assert_eq!(tunnel.inbox(stalled).unwrap().messages.capacity(), 0);
        drop(run);
        assert!(!hub.is_connected());
        assert!(tunnel.streams.lock().unwrap().is_none());
        tokio::time::timeout(Duration::from_secs(5), async {
            // Both streams end, the stalled one after what it already held.
            assert!(idle.recv().await.is_none());
            for _ in 0..CHANNEL_DEPTH {
                assert!(matches!(unread.recv().await, Some(StreamMsg::Data(_))));
            }
            assert!(unread.recv().await.is_none());
            // A connection that got the peer just before ends too.
            assert!(tunnel.register().messages.recv().await.is_none());
            // The writer let go of the peer's sink.
            assert!(to_peer_rx.next().await.is_none());
        })
        .await
        .expect("everything ended in time");
        assert!(tunnel.to_peer.is_closed());
    }

    #[tokio::test]
    async fn a_replaced_peer_that_ends_leaves_the_newer_one() {
        let hub = Hub::new();
        let (sink, _old_rx) = pipe();
        let mut old = Box::pin(hub.run_peer(futures_util::stream::pending(), sink));
        assert!(futures_util::poll!(&mut old).is_pending());
        let (sink, _new_rx) = pipe();
        let mut new = Box::pin(hub.run_peer(futures_util::stream::pending(), sink));
        assert!(futures_util::poll!(&mut new).is_pending());
        drop(old);
        assert!(hub.is_connected());
        drop(new);
        assert!(!hub.is_connected());
    }

    #[tokio::test]
    async fn forwards_to_the_target_the_peer_names() {
        let echo = echo_server().await;
        let hub = Hub::new();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve_forward(listener, hub.clone(), "fs".into(), 0));
        // No peer: the connection is closed.
        let mut c = TcpStream::connect(addr).await.unwrap();
        let mut buf = [0u8; 1];
        assert_eq!(c.read(&mut buf).await.unwrap(), 0);
        // The peer maps the target name to its own server.
        let (to_peer_tx, to_peer_rx) = pipe();
        let (to_hub_tx, to_hub_rx) = pipe();
        let hub2 = hub.clone();
        tokio::spawn(async move { hub2.run_peer(to_hub_rx, to_peer_tx).await });
        tokio::spawn(peer::serve_egress(
            to_peer_rx,
            to_hub_tx,
            move |h: String, _| async move {
                assert_eq!(h, "fs");
                TcpStream::connect(echo).await
            },
        ));
        for _ in 0..100 {
            if hub.is_connected() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let mut c = TcpStream::connect(addr).await.unwrap();
        c.write_all(b"volume").await.unwrap();
        let mut got = [0u8; 6];
        c.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"volume");
    }

    #[tokio::test]
    async fn stream_ids_in_use_are_not_taken_again() {
        let hub = Hub::new();
        let (sink, _rx) = pipe();
        let mut run = Box::pin(hub.run_peer(futures_util::stream::pending(), sink));
        assert!(futures_util::poll!(&mut run).is_pending());
        let tunnel = hub.tunnel().unwrap();
        tunnel.next_stream.store(u32::MAX, Ordering::Relaxed);
        let ids: Vec<_> = (0..3).map(|_| tunnel.register().id).collect();
        assert_eq!(ids, [u32::MAX, 0, 1]);
        tunnel.next_stream.store(u32::MAX, Ordering::Relaxed);
        assert_eq!(tunnel.register().id, 2);
    }

    #[tokio::test]
    async fn direct_connections_have_keepalive() {
        let addr = echo_server().await;
        let stream = connect("127.0.0.1", addr.port()).await.unwrap();
        let socket = TcpSocket::from_std_stream(stream.into_std().unwrap());
        assert!(socket.keepalive().unwrap());
    }

    #[tokio::test]
    async fn a_direct_target_that_does_not_answer_times_out() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (proxy, _) = listener.accept().await.unwrap();
        tokio::time::pause();
        // Not around the read: the paused clock can jump past a socket's event.
        timeout(
            OPEN_TIMEOUT * 2,
            fulfill_direct(proxy, std::future::pending()),
        )
        .await
        .expect("gives up")
        .unwrap();
        let mut reply = [0u8; 10];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply[1], 0x04);
    }

    #[test]
    fn only_a_closed_listener_ends_the_accept_loop() {
        let gone = [
            std::io::Error::from_raw_os_error(9),
            std::io::ErrorKind::InvalidInput.into(),
        ];
        assert!(gone.iter().all(listener_is_gone));
        // EMFILE, ENFILE.
        for code in [24, 23] {
            assert!(!listener_is_gone(&std::io::Error::from_raw_os_error(code)));
        }
        assert!(!listener_is_gone(
            &std::io::ErrorKind::ConnectionAborted.into()
        ));
    }
}
