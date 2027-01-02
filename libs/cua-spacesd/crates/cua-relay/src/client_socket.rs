// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Clients that are gone: what the relay holds for them is given back.
//!
//! Flow control bounds what a client that does not read makes the relay
//! buffer, and the stream budget counts it ([`crate::process_memory`]). Such a
//! client keeps its place for as long as it is there: a paused download, a
//! slow reader and one that is stuck look the same from here (an HTTP/2
//! client may say nothing for minutes while it works through its window), so
//! none of them is cut for being slow.
//!
//! One that is gone is different, and two cases were never noticed:
//!
//! - its network went away without closing the connection. The system probes
//!   an idle connection ([`tune`]). One on which something waits to be sent or
//!   acknowledged is not idle: the system gives up on it by itself, on Linux
//!   after about 15 minutes (`tcp_retries2`);
//! - it left while the relay was not reading from it, because its computer
//!   took nothing of its upload: the error waits behind bytes nobody reads.
//!
//! Only the system's word counts: the connection was reset, or nothing
//! answers any more. The end of what a client sends is not its end, it may
//! still be reading. Once it has closed the connection, its system answers the
//! next probes with a reset, after about a minute.
//!
//! Until then it keeps its one place in the budget, so what it holds is bounded
//! and only the time is long. Two kinds of client keep theirs for longer:
//!
//! - one that is there and reads nothing: for as long as it is there;
//! - one that closed while its computer takes nothing and every buffer on the
//!   way is full. Its system cannot deliver the end either, so it looks like a
//!   client that waits, until its system gives up, or the computer reads on or
//!   leaves.

use std::io;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::task::{ready, Context, Poll};
use std::time::Duration;

use futures_util::FutureExt as _;
use tokio::io::{AsyncRead, AsyncWrite, Interest, ReadBuf};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

/// A connection that carries nothing is probed after this long, then every
/// quarter of it, and ended when nobody answers.
pub const KEEPALIVE: Duration = Duration::from_secs(60);

/// Bytes the system may hold for a client beyond what is on its way to it. The
/// send buffer grows to several MiB otherwise, all of it for a client that
/// reads slowly; what is in flight is not limited, so neither is the
/// throughput.
#[cfg(target_os = "linux")]
const UNSENT_BYTES: u32 = 128 * 1024;

/// An accepted connection.
pub(crate) struct ClientSocket(Arc<TcpStream>);

impl ClientSocket {
    /// Watches `tcp`, probing it once idle for `keepalive`. The token is
    /// cancelled when the client is gone: whoever waits for something else
    /// than the connection while it uses it (a write to the computer) must
    /// wait for that too.
    pub(crate) fn watch(tcp: TcpStream, keepalive: Duration) -> (Self, CancellationToken) {
        tune(&tcp, keepalive);
        let tcp = Arc::new(tcp);
        let gone = CancellationToken::new();
        // Every 5 s by default.
        let every = keepalive / 12;
        tokio::spawn(end_when_gone(Arc::downgrade(&tcp), every, gone.clone()));
        (Self(tcp), gone)
    }
}

/// Returns when the connection is closed here, or its client is gone.
async fn end_when_gone(tcp: Weak<TcpStream>, every: Duration, gone: CancellationToken) {
    loop {
        tokio::time::sleep(every).await;
        let Some(tcp) = tcp.upgrade() else {
            return;
        };
        if is_gone(&tcp) {
            gone.cancel();
            // Wakes whoever reads or writes.
            let _ = socket2::SockRef::from(&*tcp).shutdown(std::net::Shutdown::Both);
            return;
        }
    }
}

/// Reset by the client, or given up by the system. Asks without reading: an
/// error may wait behind bytes nobody reads.
fn is_gone(tcp: &TcpStream) -> bool {
    if cfg!(windows) {
        // Winsock does not keep a reset in `SO_ERROR`: it tells whoever reads
        // or writes next, or polls. tokio always polls for it, and remembers
        // it as the end of writing, which the client's own end is not.
        let ready = tcp.ready(Interest::WRITABLE).now_or_never();
        matches!(ready, Some(Ok(ready)) if ready.is_write_closed())
    } else {
        matches!(tcp.take_error(), Ok(Some(_)))
    }
}

/// Best effort: a connection without an option works.
fn tune(tcp: &TcpStream, keepalive: Duration) {
    // Small frames (gRPC calls, yamux window updates, heartbeats) must not
    // wait for Nagle: with delayed ACKs each relayed call took about 80 ms
    // longer than the network round trip.
    let _ = tcp.set_nodelay(true);
    let socket = socket2::SockRef::from(tcp);
    let _ = socket.set_tcp_keepalive(
        &socket2::TcpKeepalive::new()
            .with_time(keepalive)
            .with_interval((keepalive / 4).max(Duration::from_secs(1))),
    );
    #[cfg(target_os = "linux")]
    let _ = socket.set_tcp_notsent_lowat(UNSENT_BYTES);
}

impl AsyncRead for ClientSocket {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            ready!(self.0.poll_read_ready(cx))?;
            match self.0.try_read_buf(buf) {
                Ok(_) => return Poll::Ready(Ok(())),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
    }
}

impl ClientSocket {
    fn poll_send(
        &self,
        cx: &mut Context<'_>,
        send: impl Fn(&TcpStream) -> io::Result<usize>,
    ) -> Poll<io::Result<usize>> {
        loop {
            ready!(self.0.poll_write_ready(cx))?;
            match send(&self.0) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                sent => return Poll::Ready(sent),
            }
        }
    }
}

impl AsyncWrite for ClientSocket {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.poll_send(cx, |tcp| tcp.try_write(buf))
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.poll_send(cx, |tcp| tcp.try_write_vectored(bufs))
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        // As tokio's own: one that is not connected any more is closed.
        match socket2::SockRef::from(&*self.0).shutdown(std::net::Shutdown::Write) {
            Err(e) if e.kind() == io::ErrorKind::NotConnected => Poll::Ready(Ok(())),
            done => Poll::Ready(done),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    /// The system counts it in seconds.
    const SHORT: Duration = Duration::from_secs(1);

    async fn pair() -> (TcpStream, ClientSocket, CancellationToken) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (io, gone) = ClientSocket::watch(listener.accept().await.unwrap().0, SHORT);
        (client, io, gone)
    }

    /// Writes until nothing more fits; the bytes it took.
    async fn fill(io: &mut (impl AsyncWrite + Unpin)) -> usize {
        let mut sent = 0;
        let chunk = [b'x'; 64 * 1024];
        while let Ok(n) = tokio::time::timeout(SHORT / 4, io.write(&chunk)).await {
            sent += n.unwrap();
        }
        sent
    }

    /// Nothing is read from a socket while what it sent waits elsewhere, so
    /// that it was reset is not read either.
    #[tokio::test]
    async fn a_client_that_left_is_noticed_behind_bytes_nobody_reads() {
        let (mut client, mut io, gone) = pair().await;
        client.write_all(b"never read").await.unwrap();
        // Closing with something unread resets the connection.
        io.write_all(b"never read either").await.unwrap();
        client.readable().await.unwrap();
        drop(client);
        tokio::time::timeout(SHORT * 5, gone.cancelled())
            .await
            .expect("noticed");
        // Whoever uses it hears it too.
        assert!(io.write_all(b"more").await.is_err());
    }

    /// None of them moves a byte for many checks and several probes.
    #[tokio::test]
    async fn clients_that_are_there_are_kept_whatever_they_do() {
        let (_idle, _idle_io, idle) = pair().await;
        let (mut unread, mut unread_io, not_reading) = pair().await;
        let sent = fill(&mut unread_io).await;
        let (mut half, mut half_io, half_closed) = pair().await;
        half.write_all(b"the last of it").await.unwrap();
        half.shutdown().await.unwrap();
        tokio::time::sleep(SHORT * 4).await;
        for gone in [idle, not_reading, half_closed] {
            assert!(!gone.is_cancelled());
        }
        // Everything arrives once they go on.
        let mut got = vec![0; sent];
        unread.read_exact(&mut got).await.unwrap();
        let mut last = [0; 14];
        half_io.read_exact(&mut last).await.unwrap();
        half_io.write_all(&last).await.unwrap();
        half.read_exact(&mut last).await.unwrap();
        assert_eq!(&last, b"the last of it");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_idle_connection_is_probed_for_a_client_that_is_gone() {
        let (_client, io, _) = pair().await;
        let socket = socket2::SockRef::from(&*io.0);
        assert!(socket.keepalive().unwrap());
        assert_eq!(socket.tcp_keepalive_time().unwrap(), SHORT);
        tune(&io.0, KEEPALIVE);
        assert_eq!(socket.tcp_keepalive_time().unwrap(), KEEPALIVE);
        assert_eq!(socket.tcp_keepalive_interval().unwrap(), KEEPALIVE / 4);
    }

    #[tokio::test]
    async fn the_watch_does_not_keep_a_connection_open() {
        let (_client, io, gone) = pair().await;
        let tcp = Arc::downgrade(&io.0);
        drop(io);
        tokio::time::sleep(SHORT / 2).await;
        assert!(tcp.upgrade().is_none());
        assert!(!gone.is_cancelled());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_system_holds_little_that_is_not_on_its_way() {
        let (_client, io, _) = pair().await;
        let unsent = socket2::SockRef::from(&*io.0).tcp_notsent_lowat();
        assert_eq!(unsent.unwrap(), UNSENT_BYTES);
    }
}
