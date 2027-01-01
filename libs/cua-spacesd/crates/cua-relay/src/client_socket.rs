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
//!   an idle connection ([`tune`]), and [`unanswered`] finds one on which the
//!   relay waits for an acknowledgement;
//! - it left while the relay was not reading from it, because its computer
//!   took nothing of its upload: the error waits behind bytes nobody reads.
//!
//! Only the system's word counts: the connection was reset, or nothing
//! answers any more. The end of what a client sends is not its end, it may
//! still be reading. Once it has closed the connection, its system answers the
//! next probes with a reset, after about a minute.
//!
//! One case stays unseen: a client that closed while its computer takes
//! nothing and every buffer on the way is full. Its system cannot deliver the
//! end either, so it looks like a client that waits. It keeps its one place
//! until its system gives up, or the computer reads on or leaves.

use std::io;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::task::{ready, Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

/// A connection that carries nothing is probed after this long, then every
/// quarter of it, and ended when nobody answers.
pub const KEEPALIVE: Duration = Duration::from_secs(60);

/// How long data may wait for an acknowledgement. A client that is there
/// acknowledges the system's probes, also one that reads nothing, and those
/// are at most two minutes apart.
#[cfg(target_os = "linux")]
const UNANSWERED: Duration = Duration::from_secs(300);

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

fn is_gone(tcp: &TcpStream) -> bool {
    // Reset by the client, or given up by the system.
    if matches!(tcp.take_error(), Ok(Some(_))) {
        return true;
    }
    #[cfg(target_os = "linux")]
    if unanswered(tcp).is_some_and(|wait| wait >= UNANSWERED) {
        return true;
    }
    false
}

/// How long ago the client acknowledged anything, while the relay waits for
/// it to. The system alone gives up after about 15 minutes, and its
/// `TCP_USER_TIMEOUT` would also end clients that answer but do not read.
#[cfg(target_os = "linux")]
fn unanswered(tcp: &TcpStream) -> Option<Duration> {
    use std::os::fd::AsRawFd as _;
    // SAFETY: plain integers, for which zero is a value.
    let mut info: libc::tcp_info = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of_val(&info) as libc::socklen_t;
    // SAFETY: the descriptor is open, and `info` has room for `len` bytes.
    let done = unsafe {
        libc::getsockopt(
            tcp.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            std::ptr::from_mut(&mut info).cast(),
            &mut len,
        )
    };
    let waits = info.tcpi_unacked > 0 || info.tcpi_probes > 0;
    (done == 0 && waits).then(|| Duration::from_millis(info.tcpi_last_ack_recv.into()))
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

    /// Makes `client` a host that is off the network: what reaches its socket
    /// is dropped, and nothing answers.
    #[cfg(target_os = "linux")]
    fn vanish(client: &TcpStream) {
        const RETURN: u16 = 0x06;
        let drop_all = [socket2::SockFilter::new(RETURN, 0, 0, 0)];
        socket2::SockRef::from(client)
            .attach_filter(&drop_all)
            .unwrap();
    }

    /// A few bytes never fill anything, and the system does not probe a
    /// connection on which something waits to be acknowledged.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_small_answer_nobody_acknowledges_is_seen_to_wait() {
        let (client, mut io, _) = pair().await;
        io.write_all(b"ok").await.unwrap();
        tokio::time::sleep(SHORT).await;
        assert_eq!(unanswered(&io.0), None, "acknowledged");
        vanish(&client);
        io.write_all(b"ok").await.unwrap();
        tokio::time::sleep(SHORT * 2).await;
        assert!(unanswered(&io.0).unwrap() >= SHORT * 2);
    }

    /// It answers the system's probes: they start the wait again.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_client_that_reads_nothing_still_answers() {
        let (_client, mut io, _) = pair().await;
        fill(&mut io).await;
        let mut before = Duration::ZERO;
        for _ in 0..50 {
            tokio::time::sleep(SHORT / 10).await;
            let waited = unanswered(&io.0).unwrap_or_default();
            if waited < before {
                return;
            }
            before = waited;
        }
        panic!("no answer for {before:?}");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_system_holds_little_that_is_not_on_its_way() {
        let (_client, io, _) = pair().await;
        let unsent = socket2::SockRef::from(&*io.0).tcp_notsent_lowat();
        assert_eq!(unsent.unwrap(), UNSENT_BYTES);
    }
}
