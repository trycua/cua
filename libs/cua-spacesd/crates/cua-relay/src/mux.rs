// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Drives one yamux connection on a task and hands out streams.

use std::collections::VecDeque;
use std::future::{poll_fn, Future as _};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

use futures_util::io::{AsyncRead, AsyncWrite};
use futures_util::task::AtomicWaker;
use tokio::sync::{mpsc, oneshot};

use crate::egress::{Budget, Refusal, MAX_CHUNK};

/// Largest number of concurrent streams on one machine connection (the
/// yamux-level cap; [`crate::server::RelayConfig::max_streams_per_machine`]
/// is the application-level one checked per request, normally lower). Safe
/// default, down from the earlier 1024: kept low deliberately (S7) since
/// [`DEFAULT_WINDOW_BYTES`] must grow with it (yamux requires the
/// connection window to be at least 256 KiB per stream).
pub const MAX_STREAMS: usize = 256;

/// Default per-machine yamux connection receive window: the most one
/// machine's connection buffers across all of its streams at once (S7).
/// Down from an earlier 1 GiB, which let a single machine with enough slow
/// readers exhaust the relay pod's memory on its own; this is deliberately
/// just [`MAX_STREAMS`] `* 256 KiB` (yamux's per-stream default), the
/// smallest value yamux accepts for that stream count, so widen
/// [`MAX_STREAMS`] and this together if you need bigger per-stream
/// throughput.
pub const DEFAULT_WINDOW_BYTES: usize = MAX_STREAMS * 256 * 1024;

/// The yamux stream cap of the computer's end. Twice what a relay opens by
/// default: a stream the relay has let go of still counts here until the
/// local connection behind it closes, and one stream over the cap ends the
/// whole tunnel.
pub const COMPUTER_MAX_STREAMS: usize = 2 * MAX_STREAMS;

/// The receive window that goes with [`COMPUTER_MAX_STREAMS`].
pub const COMPUTER_WINDOW_BYTES: usize = COMPUTER_MAX_STREAMS * 256 * 1024;

/// Largest WebSocket message a tunnel carries: one yamux frame, its header
/// (12 bytes) and the longest body yamux reads (1 MiB). A partial message is
/// held in memory outside the connection's receive window, so it must not be
/// allowed to grow past what a frame can be.
pub const MAX_MESSAGE_BYTES: usize = 1024 * 1024 + 12;

/// The relay's WebSocket read buffer per tunnel: a few yamux frames of the
/// usual 16 KiB (a larger one grows it for that read). The library's default
/// of 128 KiB is allocated for every connected computer.
pub const READ_BUFFER_BYTES: usize = 32 * 1024;

/// Most streams this end opens on a connection capped at `max_streams`. The
/// rest are the peer's (its heartbeats).
pub fn max_outbound(max_streams: usize) -> usize {
    max_streams.saturating_sub((max_streams / 16).max(1)).max(1)
}

/// yamux configuration shared by both ends. `max_streams` and
/// `window_bytes` are the per-machine caps (S7); `window_bytes` must be at
/// least `max_streams * 256 KiB` (yamux's own per-stream default window) or
/// this panics, the way `yamux::Config` itself asserts.
pub fn config(max_streams: usize, window_bytes: usize) -> yamux::Config {
    let mut config = yamux::Config::default();
    config.set_max_num_streams(max_streams);
    config.set_max_connection_receive_window(Some(window_bytes));
    config
}

type OpenReply = oneshot::Sender<Result<MuxStream, yamux::ConnectionError>>;

/// The streams of a connection that are still held, and its driver.
#[derive(Default)]
struct Live {
    streams: AtomicUsize,
    driver: AtomicWaker,
}

/// One held stream in [`Live`].
struct Slot(Arc<Live>);

impl Slot {
    fn new(live: &Arc<Live>) -> Self {
        live.streams.fetch_add(1, Ordering::AcqRel);
        Self(live.clone())
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.streams.fetch_sub(1, Ordering::AcqRel);
        self.0.driver.wake();
    }
}

/// A stream of a running connection.
pub struct MuxStream {
    // Dropped before the slot: a slot that is free belongs to a stream yamux
    // can already forget.
    inner: yamux::Stream,
    _slot: Slot,
}

impl AsyncRead for MuxStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for MuxStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_close(cx)
    }
}

/// Notes whether the transport took the last write. While it does not, yamux
/// keeps counting streams that were dropped.
struct WriteWatch<T> {
    inner: T,
    blocked: Arc<AtomicBool>,
}

impl<T: AsyncRead + Unpin> AsyncRead for WriteWatch<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for WriteWatch<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let result = Pin::new(&mut self.inner).poll_write(cx, buf);
        self.blocked.store(result.is_pending(), Ordering::Relaxed);
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_close(cx)
    }
}

/// Opens outbound streams on a running connection.
#[derive(Clone)]
pub struct MuxHandle {
    open: mpsc::Sender<OpenReply>,
    close: tokio_util::sync::CancellationToken,
}

impl MuxHandle {
    /// Opens a stream. Fails once the connection is gone, and with
    /// [`std::io::ErrorKind::WouldBlock`] while [`max_outbound`] streams are
    /// held (the connection and its streams go on).
    pub async fn open(&self) -> std::io::Result<MuxStream> {
        let (tx, rx) = oneshot::channel();
        self.open
            .send(tx)
            .await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::NotConnected, "tunnel closed"))?;
        rx.await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::NotConnected, "tunnel closed"))?
            .map_err(|e| {
                let kind = match e {
                    yamux::ConnectionError::TooManyStreams => std::io::ErrorKind::WouldBlock,
                    _ => std::io::ErrorKind::ConnectionAborted,
                };
                std::io::Error::new(kind, e.to_string())
            })
    }

    /// Closes the connection cleanly: the driver stops accepting streams,
    /// sends the yamux GoAway and the close frame of the transport, and
    /// ends. The peer sees an orderly end of the connection (and
    /// reconnects), not a reset. Streams still open are cut, so call it
    /// after they finish.
    pub fn close(&self) {
        self.close.cancel();
    }

    /// True once the driver task has stopped.
    pub fn is_closed(&self) -> bool {
        self.open.is_closed()
    }
}

/// Runs `io` as a yamux connection until it ends. Inbound streams go to
/// `inbound` (dropped, which resets them, if the receiver is full).
pub fn spawn<T>(
    io: T,
    mode: yamux::Mode,
    inbound: mpsc::Sender<MuxStream>,
    max_streams: usize,
    window_bytes: usize,
) -> (
    MuxHandle,
    tokio::task::JoinHandle<Result<(), yamux::ConnectionError>>,
)
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (open_tx, mut open_rx) = mpsc::channel::<OpenReply>(256);
    let write_blocked = Arc::new(AtomicBool::new(false));
    let io = WriteWatch {
        inner: io,
        blocked: write_blocked.clone(),
    };
    let mut connection = yamux::Connection::new(io, config(max_streams, window_bytes), mode);
    let max_outbound = max_outbound(max_streams);
    let close = tokio_util::sync::CancellationToken::new();
    let closing = close.clone();
    let task = tokio::spawn(async move {
        let mut pending: VecDeque<OpenReply> = VecDeque::new();
        let live = Arc::new(Live::default());
        // At least the streams yamux counts against its cap.
        let mut counted = 0usize;
        let mut close_requested = Box::pin(closing.cancelled_owned());
        let result = poll_fn(|cx: &mut Context<'_>| {
            if close_requested.as_mut().poll(cx).is_ready() {
                // Orderly close: flushes the GoAway and closes the transport.
                return match connection.poll_close(cx) {
                    Poll::Ready(result) => Poll::Ready(result),
                    Poll::Pending => Poll::Pending,
                };
            }
            live.driver.register(cx.waker());
            while let Poll::Ready(Some(reply)) = open_rx.poll_recv(cx) {
                pending.push_back(reply);
            }
            loop {
                loop {
                    let held = live.streams.load(Ordering::Acquire);
                    match connection.poll_next_inbound(cx) {
                        Poll::Ready(Some(Ok(stream))) => {
                            counted += 1;
                            let _ = inbound.try_send(MuxStream {
                                inner: stream,
                                _slot: Slot::new(&live),
                            });
                        }
                        Poll::Ready(Some(Err(e))) => return Poll::Ready(Err(e)),
                        Poll::Ready(None) => return Poll::Ready(Ok(())),
                        Poll::Pending => {
                            // It has now forgotten every stream dropped before
                            // this poll, unless it could not write.
                            if !write_blocked.load(Ordering::Relaxed) {
                                counted = held;
                            }
                            break;
                        }
                    }
                }
                let mut progress = false;
                while let Some(reply) = pending.pop_front() {
                    if reply.is_closed() {
                        continue;
                    }
                    // yamux answers one stream too many by ending the
                    // connection, so it is never asked for one.
                    if live.streams.load(Ordering::Acquire) >= max_outbound {
                        let _ = reply.send(Err(yamux::ConnectionError::TooManyStreams));
                        continue;
                    }
                    if counted >= max_outbound {
                        pending.push_front(reply);
                        break;
                    }
                    match connection.poll_new_outbound(cx) {
                        Poll::Ready(result) => {
                            progress = true;
                            let result = result.map(|stream| {
                                counted += 1;
                                MuxStream {
                                    inner: stream,
                                    _slot: Slot::new(&live),
                                }
                            });
                            let _ = reply.send(result);
                        }
                        Poll::Pending => {
                            pending.push_front(reply);
                            break;
                        }
                    }
                }
                // A new stream, or the end of the connection, is polled for
                // at once.
                if !progress {
                    return Poll::Pending;
                }
            }
        })
        .await;
        for reply in pending.drain(..) {
            let _ = reply.send(Err(yamux::ConnectionError::Closed));
        }
        result
    });
    (
        MuxHandle {
            open: open_tx,
            close,
        },
        task,
    )
}

/// Byte counters for a machine.
#[derive(Debug, Default)]
pub struct Counters {
    /// Bytes from clients to the machine.
    pub to_machine: AtomicU64,
    /// Bytes from the machine to clients.
    pub from_machine: AtomicU64,
}

/// A client stream of a machine: counts its bytes into [`Counters`] and
/// spends the relay's monthly budget on them. Once the budget refuses, reads
/// and writes fail and the stream ends.
pub struct Counted<S> {
    inner: S,
    counters: Arc<Counters>,
    budget: Arc<Budget>,
    refused: Arc<OnceLock<Refusal>>,
}

impl<S> Counted<S> {
    /// Wraps `inner`.
    pub fn new(inner: S, counters: Arc<Counters>, budget: Arc<Budget>) -> Self {
        Self {
            inner,
            counters,
            budget,
            refused: Arc::default(),
        }
    }

    /// Where the refusal that ended the stream is noted. HTTP libraries do
    /// not hand it back: some keep only the text of an I/O error.
    pub fn refused(&self) -> Arc<OnceLock<Refusal>> {
        self.refused.clone()
    }

    fn refuse<T>(&self, refusal: Refusal) -> Poll<std::io::Result<T>> {
        let _ = self.refused.set(refusal);
        Poll::Ready(Err(std::io::Error::other(refusal)))
    }
}

/// The bytes a finished read or write moved.
fn moved(result: &Poll<std::io::Result<usize>>) -> usize {
    match result {
        Poll::Ready(Ok(n)) => *n,
        _ => 0,
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Counted<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        let len = buf.len().min(MAX_CHUNK);
        let reserved = match self.budget.poll_reserve(cx, len) {
            Poll::Ready(Ok(reserved)) => reserved,
            Poll::Ready(Err(refusal)) => return self.refuse(refusal),
            Poll::Pending => return Poll::Pending,
        };
        let result = Pin::new(&mut self.inner).poll_read(cx, &mut buf[..len]);
        let moved = moved(&result);
        self.budget.settle(reserved, moved);
        self.counters
            .from_machine
            .fetch_add(moved as u64, Ordering::Relaxed);
        result
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Counted<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let len = buf.len().min(MAX_CHUNK);
        let reserved = match self.budget.poll_reserve(cx, len) {
            Poll::Ready(Ok(reserved)) => reserved,
            Poll::Ready(Err(refusal)) => return self.refuse(refusal),
            Poll::Pending => return Poll::Pending,
        };
        let result = Pin::new(&mut self.inner).poll_write(cx, &buf[..len]);
        let moved = moved(&result);
        self.budget.settle(reserved, moved);
        self.counters
            .to_machine
            .fetch_add(moved as u64, Ordering::Relaxed);
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_close(cx)
    }
}
