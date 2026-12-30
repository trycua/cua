//! Hotspot (reverse-SOCKS egress) tunnel protocol.
//!
//! cua-spacesd runs a SOCKS5 listener on guest loopback and relays each
//! outbound connection over one message channel (a WebSocket in practice) to
//! a *peer* that performs the real egress from its own network. This crate
//! holds the parts both sides share: the frame codec ([`frame`]) and the
//! peer ([`peer::serve_egress`], used by the SDK). The listener side (the
//! SOCKS server and its hub) stays in the driver's `cua-spacesd-socks`.
//!
//! One tunnel frame per binary message:
//! ```text
//! [op:u8][stream:u32 BE][payload…]
//!   OPEN(1)     proxy→peer  payload = [port:u16 BE][host:utf8]
//!   OPEN_OK(2)  peer→proxy  payload = —
//!   OPEN_ERR(3) peer→proxy  payload = reason:utf8
//!   DATA(4)     both        payload = bytes
//!   CLOSE(5)    both        payload = —
//! ```

pub mod frame;
pub use frame::Frame;

/// Frames buffered per direction before backpressure.
pub const CHANNEL_DEPTH: usize = 64;
/// Read size for relayed TCP streams.
pub const READ_CHUNK: usize = 32 * 1024;

/// The egress peer: the side that dials targets from its own network.
pub mod peer {
    use super::{CHANNEL_DEPTH, Frame, READ_CHUNK};
    use futures_util::{Sink, SinkExt, Stream, StreamExt};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
    use tokio::task::JoinSet;
    use tokio::time::{Instant, sleep, timeout, timeout_at};

    /// Streams one channel may have open, dialing ones included. Further
    /// ones are refused.
    pub(crate) const MAX_STREAMS: usize = 1024;
    /// How long a target may take to be connected.
    pub(crate) const OPEN_TIMEOUT: Duration = Duration::from_secs(60);
    /// How long a target may take over one frame while the channel waits
    /// for it. All streams share the channel, so they wait too: past this
    /// the stream is closed.
    pub(crate) const STALL_TIMEOUT: Duration = Duration::from_secs(10);
    /// How long a stream that one side has ended may take to deliver what
    /// is still on its way.
    pub(crate) const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
    /// Bytes held for one target. A larger frame is held alone.
    pub(crate) const MAX_QUEUED_BYTES: usize = 512 * 1024;

    /// Bytes for a target, and their share of [`MAX_QUEUED_BYTES`].
    type Queued = (Vec<u8>, OwnedSemaphorePermit);

    /// The channel's end of one stream. Dropping it is the guest's `CLOSE`:
    /// what is queued is still written.
    struct StreamEntry {
        data: mpsc::Sender<Queued>,
        budget: Arc<Semaphore>,
        /// When the target was given the frame it is taking now, or took
        /// its last one.
        busy_since: Arc<Mutex<Instant>>,
        /// Ends the stream at once, whatever it still holds.
        reset: oneshot::Sender<()>,
    }

    impl StreamEntry {
        /// Queues `bytes`, waiting for room. False once the target has
        /// taken [`STALL_TIMEOUT`] over one frame.
        async fn queue(&self, bytes: Vec<u8>) -> bool {
            // An empty frame counts too, so a full budget means idle.
            let share = bytes.len().clamp(1, MAX_QUEUED_BYTES);
            if self.budget.available_permits() == MAX_QUEUED_BYTES {
                *self.busy_since.lock().expect("busy_since") = Instant::now();
            }
            let queued = async {
                let budget = self.budget.clone();
                if let Ok(permit) = budget.acquire_many_owned(share as u32).await {
                    // Fails when the stream has ended: nobody wants it.
                    let _ = self.data.send((bytes, permit)).await;
                }
            };
            tokio::pin!(queued);
            // The clock runs from the frame the target is on, not from this
            // call: targets that stall together are found out together.
            loop {
                let deadline = *self.busy_since.lock().expect("busy_since") + STALL_TIMEOUT;
                if timeout_at(deadline, &mut queued).await.is_ok() {
                    return true;
                }
                if *self.busy_since.lock().expect("busy_since") + STALL_TIMEOUT == deadline {
                    return false;
                }
            }
        }
    }

    /// The target's end of one stream.
    struct TargetEnd {
        stream: u32,
        data: mpsc::Receiver<Queued>,
        busy_since: Arc<Mutex<Instant>>,
        /// `Ok` is a reset, `Err` the guest's `CLOSE`.
        ended: oneshot::Receiver<()>,
        out: mpsc::Sender<Frame>,
    }

    fn stream_pair(stream: u32, out: mpsc::Sender<Frame>) -> (StreamEntry, TargetEnd) {
        let (data_tx, data) = mpsc::channel(CHANNEL_DEPTH);
        let (reset, ended) = oneshot::channel();
        let busy_since = Arc::new(Mutex::new(Instant::now()));
        let entry = StreamEntry {
            data: data_tx,
            budget: Arc::new(Semaphore::new(MAX_QUEUED_BYTES)),
            busy_since: busy_since.clone(),
            reset,
        };
        let target = TargetEnd {
            stream,
            data,
            busy_since,
            ended,
            out,
        };
        (entry, target)
    }

    impl TargetEnd {
        /// Dials and relays. The stream's last frame is always an
        /// `OPEN_ERR` or a `CLOSE`, sent once the target is let go.
        async fn run<F, T>(mut self, connect: F)
        where
            F: Future<Output = std::io::Result<T>>,
            T: AsyncRead + AsyncWrite,
        {
            let (stream, out) = (self.stream, self.out.clone());
            let connected = tokio::select! {
                connected = timeout(OPEN_TIMEOUT, connect) => connected,
                // Nobody waits for the target any more.
                _ = &mut self.ended => {
                    let _ = out.send(Frame::Close { stream }).await;
                    return;
                }
            };
            let last = match connected {
                Ok(Ok(target)) => {
                    self.relay(target).await;
                    Frame::Close { stream }
                }
                Ok(Err(error)) => Frame::OpenErr {
                    stream,
                    reason: error.to_string(),
                },
                Err(_) => Frame::OpenErr {
                    stream,
                    reason: "the target did not answer in time".into(),
                },
            };
            let _ = out.send(last).await;
        }

        async fn relay<T: AsyncRead + AsyncWrite>(self, target: T) {
            let TargetEnd {
                stream,
                mut data,
                busy_since,
                ended,
                out,
            } = self;
            let (mut reader, mut writer) = tokio::io::split(target);
            // The two directions wait for nothing of each other: a target
            // may write all it has before it reads.
            let up = async move {
                let progress = || *busy_since.lock().expect("busy_since") = Instant::now();
                while let Some((bytes, _share)) = data.recv().await {
                    progress();
                    writer.write_all(&bytes).await?;
                    writer.flush().await?;
                    progress();
                }
                writer.shutdown().await
            };
            let down = async {
                if out.send(Frame::OpenOk { stream }).await.is_err() {
                    return;
                }
                let mut buf = vec![0u8; READ_CHUNK];
                while let Ok(n @ 1..) = reader.read(&mut buf).await {
                    let bytes = buf[..n].to_vec();
                    if out.send(Frame::Data { stream, bytes }).await.is_err() {
                        return;
                    }
                }
            };
            tokio::pin!(down);
            let relayed = async {
                let written = tokio::select! {
                    written = up => written,
                    _ = &mut down => return,
                };
                // A target that takes no more may have answered already.
                if written.is_err() {
                    let _ = timeout(DRAIN_TIMEOUT, down).await;
                }
            };
            let ended = async {
                if ended.await.is_err() {
                    // The guest's CLOSE: `up` ends after what is queued.
                    sleep(DRAIN_TIMEOUT).await;
                }
            };
            tokio::select! {
                _ = relayed => {}
                _ = ended => {}
            }
        }
    }

    /// Refuses `OPEN`s without ever holding up the channel.
    struct Refusals {
        out: mpsc::Sender<Frame>,
        waiting: JoinSet<()>,
    }

    impl Refusals {
        fn refuse(&mut self, stream: u32, reason: &str) {
            while self.waiting.try_join_next().is_some() {}
            let refusal = Frame::OpenErr {
                stream,
                reason: reason.into(),
            };
            if let Err(mpsc::error::TrySendError::Full(refusal)) = self.out.try_send(refusal) {
                // A guest that floods and does not read gets no answer.
                if self.waiting.len() < MAX_STREAMS {
                    let out = self.out.clone();
                    self.waiting.spawn(async move {
                        let _ = out.send(refusal).await;
                    });
                }
            }
        }
    }

    /// Serves the peer end of a hotspot channel: dials every `OPEN` with
    /// `dial` and relays bytes, until the channel ends in either direction.
    ///
    /// The guest chooses the host and port, and this crate has no rules
    /// about them: `dial` decides what may be reached. One that resolves
    /// names must check every address and connect to the ones it checked.
    pub async fn serve_egress<S, K, D, F>(source: S, sink: K, dial: D)
    where
        S: Stream<Item = Vec<u8>> + Unpin + Send,
        K: Sink<Vec<u8>> + Unpin + Send + 'static,
        D: Fn(String, u16) -> F + Send + Sync + 'static,
        F: std::future::Future<Output = std::io::Result<TcpStream>> + Send + 'static,
    {
        serve_streams(source, sink, dial).await
    }

    /// [`serve_egress`] for any byte stream, not only TCP: the host serves
    /// a Space's spawn channel with in-memory streams to its own API.
    pub async fn serve_streams<S, K, D, F, T>(mut source: S, mut sink: K, dial: D)
    where
        S: Stream<Item = Vec<u8>> + Unpin + Send,
        K: Sink<Vec<u8>> + Unpin + Send + 'static,
        D: Fn(String, u16) -> F + Send + Sync + 'static,
        F: std::future::Future<Output = std::io::Result<T>> + Send + 'static,
        T: AsyncRead + AsyncWrite + Send + 'static,
    {
        let (out_tx, mut out_rx) = mpsc::channel::<Frame>(CHANNEL_DEPTH);
        // Sets, so that dropping this future ends their tasks too.
        let mut writer = JoinSet::new();
        writer.spawn(async move {
            while let Some(frame) = out_rx.recv().await {
                if sink.send(frame.encode()).await.is_err() {
                    break;
                }
            }
        });
        let mut tasks = JoinSet::new();
        let mut refusals = Refusals {
            out: out_tx.clone(),
            waiting: JoinSet::new(),
        };
        let mut streams: HashMap<u32, StreamEntry> = HashMap::new();
        let read = async {
            while let Some(message) = source.next().await {
                let mut some_ended = false;
                while tasks.try_join_next().is_some() {
                    some_ended = true;
                }
                if some_ended {
                    streams.retain(|_, entry| !entry.data.is_closed());
                }
                let frame = match Frame::decode(&message) {
                    Ok(frame) => frame,
                    Err(why) => {
                        // Unanswered, its client would wait for good.
                        if let Some(stream) = Frame::open_stream(&message) {
                            refusals.refuse(stream, why);
                        }
                        continue;
                    }
                };
                match frame {
                    Frame::Open { stream, host, port } => {
                        if streams.get(&stream).is_some_and(|s| !s.data.is_closed()) {
                            refusals.refuse(stream, "the stream is already open");
                            continue;
                        }
                        if tasks.len() >= MAX_STREAMS {
                            refusals.refuse(stream, "too many open connections");
                            continue;
                        }
                        let (entry, target) = stream_pair(stream, out_tx.clone());
                        streams.insert(stream, entry);
                        tasks.spawn(target.run(dial(host, port)));
                    }
                    Frame::Data { stream, bytes } => {
                        // Backpressure for a slow target, but one that takes
                        // nothing must not hold all the others.
                        if let Some(entry) = streams.get(&stream)
                            && !entry.queue(bytes).await
                            && let Some(entry) = streams.remove(&stream)
                        {
                            let _ = entry.reset.send(());
                        }
                    }
                    Frame::Close { stream } => {
                        streams.remove(&stream);
                    }
                    Frame::OpenOk { .. } | Frame::OpenErr { .. } => {}
                }
            }
        };
        tokio::select! {
            _ = read => {}
            // Nothing reaches the guest any more.
            _ = writer.join_next() => {}
        }
        tasks.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::mpsc;
    use tokio::time::{Instant, timeout};

    /// The next frame from the peer (bounded wait).
    async fn next(rx: &mut mpsc::Receiver<Vec<u8>>) -> Frame {
        let m = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("frame within 5 s")
            .expect("peer open");
        Frame::decode(&m).unwrap()
    }

    #[tokio::test]
    async fn peer_dials_relays_and_reports_failures() {
        let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_addr = echo.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = echo.accept().await.unwrap();
            let mut b = [0u8; 64];
            let n = s.read(&mut b).await.unwrap();
            s.write_all(&b[..n]).await.unwrap();
        });

        let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>(16);
        let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(16);
        let source = futures_util::stream::unfold(in_rx, |mut rx| async move {
            rx.recv().await.map(|m| (m, rx))
        });
        let sink = futures_util::sink::unfold(out_tx, |tx, m: Vec<u8>| async move {
            tx.send(m).await.map_err(|_| ())?;
            Ok::<_, ()>(tx)
        });
        tokio::spawn(peer::serve_egress(
            Box::pin(source),
            Box::pin(sink),
            |host: String, port| async move {
                if host == "refused.invalid" {
                    return Err(std::io::Error::other("refused"));
                }
                TcpStream::connect((host.as_str(), port)).await
            },
        ));
        let send = |f: Frame| {
            let tx = in_tx.clone();
            async move { tx.send(f.encode()).await.unwrap() }
        };
        send(Frame::Open {
            stream: 9,
            host: "refused.invalid".into(),
            port: 1,
        })
        .await;
        assert!(matches!(
            next(&mut out_rx).await,
            Frame::OpenErr { stream: 9, .. }
        ));

        send(Frame::Open {
            stream: 1,
            host: "127.0.0.1".into(),
            port: echo_addr.port(),
        })
        .await;
        assert_eq!(next(&mut out_rx).await, Frame::OpenOk { stream: 1 });
        send(Frame::Data {
            stream: 1,
            bytes: b"ping".to_vec(),
        })
        .await;
        assert_eq!(
            next(&mut out_rx).await,
            Frame::Data {
                stream: 1,
                bytes: b"ping".to_vec()
            }
        );
        assert_eq!(next(&mut out_rx).await, Frame::Close { stream: 1 });
    }

    #[tokio::test]
    async fn aborting_peer_drops_its_writer_and_open_stream() {
        let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>(1);
        let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(1);
        let source = futures_util::stream::unfold(in_rx, |mut rx| async move {
            rx.recv().await.map(|m| (m, rx))
        });
        let sink = futures_util::sink::unfold(out_tx, |tx, m: Vec<u8>| async move {
            tx.send(m).await.map_err(|_| ())?;
            Ok::<_, ()>(tx)
        });
        let (guest, mut target) = tokio::io::duplex(16);
        let guest = std::sync::Mutex::new(Some(guest));
        let peer = tokio::spawn(peer::serve_streams(
            Box::pin(source),
            Box::pin(sink),
            move |_, _| std::future::ready(Ok(guest.lock().unwrap().take().unwrap())),
        ));
        in_tx
            .send(
                Frame::Open {
                    stream: 1,
                    host: "test".into(),
                    port: 1,
                }
                .encode(),
            )
            .await
            .unwrap();
        assert_eq!(next(&mut out_rx).await, Frame::OpenOk { stream: 1 });

        // Keep the incoming channel and target open while ending the owner.
        peer.abort();
        assert!(peer.await.unwrap_err().is_cancelled());
        tokio::time::timeout(Duration::from_secs(1), async {
            assert_eq!(out_rx.recv().await, None);
            assert_eq!(target.read(&mut [0; 1]).await.unwrap(), 0);
        })
        .await
        .expect("aborting the peer closes its writer and target");
        drop(in_tx);
    }

    type Dialing<T> = std::pin::Pin<Box<dyn Future<Output = std::io::Result<T>> + Send>>;

    /// A peer under test, as its guest sees it.
    struct Guest {
        to_peer: mpsc::Sender<Vec<u8>>,
        from_peer: mpsc::Receiver<Vec<u8>>,
        peer: tokio::task::JoinHandle<()>,
    }

    impl Guest {
        fn new<T>(dial: impl Fn(String, u16) -> Dialing<T> + Send + Sync + 'static) -> Guest
        where
            T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + 'static,
        {
            let (to_peer, mut source) = mpsc::channel::<Vec<u8>>(1);
            let (sink, from_peer) = mpsc::channel::<Vec<u8>>(1);
            let sink = futures_util::sink::unfold(sink, |tx, m: Vec<u8>| async move {
                tx.send(m).await.map_err(|_| ())?;
                Ok::<_, ()>(tx)
            });
            let peer = tokio::spawn(peer::serve_streams(
                futures_util::stream::poll_fn(move |cx| source.poll_recv(cx)),
                Box::pin(sink),
                dial,
            ));
            Guest {
                to_peer,
                from_peer,
                peer,
            }
        }

        /// Every dial answers with a pipe of `size` bytes, whose other end
        /// the receiver gets.
        fn with_targets(size: usize) -> (Guest, mpsc::UnboundedReceiver<DuplexStream>) {
            let (tx, rx) = mpsc::unbounded_channel();
            let guest = Guest::new(move |_, _| {
                let (ours, theirs) = tokio::io::duplex(size);
                let _ = tx.send(theirs);
                Box::pin(std::future::ready(Ok(ours)))
            });
            (guest, rx)
        }

        async fn send(&self, frame: Frame) {
            self.send_raw(frame.encode()).await;
        }

        async fn send_raw(&self, message: Vec<u8>) {
            timeout(Duration::from_secs(60), self.to_peer.send(message))
                .await
                .expect("the peer keeps reading")
                .unwrap();
        }

        async fn open(&self, stream: u32) {
            let host = "target".into();
            self.send(Frame::Open {
                stream,
                host,
                port: 1,
            })
            .await;
        }

        async fn data(&self, stream: u32, len: usize) {
            let bytes = vec![b'u'; len];
            self.send(Frame::Data { stream, bytes }).await;
        }

        async fn next(&mut self) -> Frame {
            let message = timeout(Duration::from_secs(120), self.from_peer.recv())
                .await
                .expect("a frame in time")
                .expect("peer open");
            Frame::decode(&message).unwrap()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_upload_does_not_wait_for_the_download_or_the_other_way() {
        const TOTAL: usize = 4 << 20;
        let (guest, mut targets) = Guest::with_targets(1024);
        let Guest {
            to_peer,
            mut from_peer,
            peer: _peer,
        } = guest;
        let open = Frame::Open {
            stream: 1,
            host: "t".into(),
            port: 1,
        };
        to_peer.send(open.encode()).await.unwrap();
        // The target writes all it has before it reads.
        let mut target = targets.recv().await.unwrap();
        let target = tokio::spawn(async move {
            target.write_all(&vec![b'd'; TOTAL]).await.unwrap();
            let mut got = vec![0; TOTAL];
            target.read_exact(&mut got).await.unwrap();
            target
        });
        // The guest sends all it has before it reads.
        let run = async {
            let read = async {
                let mut got = 0;
                while got < TOTAL {
                    let m = from_peer.recv().await.unwrap();
                    if let Frame::Data { bytes, .. } = Frame::decode(&m).unwrap() {
                        got += bytes.len();
                    }
                }
            };
            let write = async {
                for _ in 0..TOTAL / READ_CHUNK {
                    let bytes = vec![b'u'; READ_CHUNK];
                    let data = Frame::Data { stream: 1, bytes };
                    to_peer.send(data.encode()).await.unwrap();
                }
            };
            tokio::join!(read, write);
            target.await.unwrap()
        };
        timeout(Duration::from_secs(5), run)
            .await
            .expect("both directions finish");
    }

    #[tokio::test(start_paused = true)]
    async fn targets_that_take_nothing_hold_the_others_once_and_are_closed() {
        const STALLED: u32 = 8;
        let (mut guest, mut targets) = Guest::with_targets(16);
        let mut held = vec![];
        for stream in 0..=STALLED {
            guest.open(stream).await;
            assert_eq!(guest.next().await, Frame::OpenOk { stream });
            held.push(targets.recv().await.unwrap());
        }
        let started = Instant::now();
        // Nearly full queues first, so that all of them stall together.
        for frames in [CHANNEL_DEPTH, 8] {
            for stream in 0..STALLED {
                for _ in 0..frames {
                    guest.data(stream, 100).await;
                }
            }
        }
        guest.data(STALLED, 4).await;
        let mut got = [0; 4];
        held[STALLED as usize].read_exact(&mut got).await.unwrap();
        assert!(started.elapsed() < peer::STALL_TIMEOUT * 2);
        let mut closed = vec![];
        for _ in 0..STALLED {
            let Frame::Close { stream } = guest.next().await else {
                panic!("only closes");
            };
            closed.push(stream);
        }
        closed.sort();
        assert_eq!(closed, Vec::from_iter(0..STALLED));
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_target_and_an_idle_one_are_not_stalled() {
        let (mut guest, mut targets) = Guest::with_targets(1024);
        guest.open(1).await;
        assert_eq!(guest.next().await, Frame::OpenOk { stream: 1 });
        let mut target = targets.recv().await.unwrap();
        // Idle far longer than a stall, then more than the queue holds.
        tokio::time::sleep(peer::STALL_TIMEOUT * 10).await;
        const FRAMES: usize = CHANNEL_DEPTH * 3;
        let reader = tokio::spawn(async move {
            let mut frame = vec![0; 1024];
            for _ in 0..FRAMES {
                tokio::time::sleep(peer::STALL_TIMEOUT / 2).await;
                target.read_exact(&mut frame).await.unwrap();
            }
            target
        });
        for _ in 0..FRAMES {
            guest.data(1, 1024).await;
        }
        let _target = reader.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_target_is_held_a_bounded_number_of_bytes() {
        let (mut guest, mut targets) = Guest::with_targets(16);
        guest.open(1).await;
        assert_eq!(guest.next().await, Frame::OpenOk { stream: 1 });
        let _target = targets.recv().await.unwrap();
        let mut taken = 0;
        let frame = Frame::Data {
            stream: 1,
            bytes: vec![0; peer::MAX_QUEUED_BYTES],
        }
        .encode();
        while timeout(Duration::from_secs(1), guest.to_peer.send(frame.clone()))
            .await
            .is_ok()
        {
            taken += 1;
            assert!(taken < 8, "large frames pile up");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_flood_of_opens_is_refused_past_the_limit() {
        let live = std::sync::Arc::new(());
        let count = live.clone();
        let mut guest = Guest::new::<DuplexStream>(move |_, _| {
            let dialing = count.clone();
            Box::pin(async move {
                let _dialing = dialing;
                std::future::pending().await
            })
        });
        // One reference is this test's, one the dial function's.
        let dialing = || std::sync::Arc::strong_count(&live) - 2;
        // The guest does not read: neither dials nor refusals may pile up,
        // and the peer keeps reading.
        let max = peer::MAX_STREAMS as u32;
        for stream in 0..max * 4 {
            guest.open(stream).await;
        }
        guest.data(0, 1).await;
        assert_eq!(dialing(), peer::MAX_STREAMS);
        assert!(matches!(guest.next().await, Frame::OpenErr { stream, .. } if stream >= max));
        // A closed stream makes room.
        while timeout(Duration::from_secs(1), guest.from_peer.recv())
            .await
            .is_ok()
        {}
        guest.send(Frame::Close { stream: 5 }).await;
        assert_eq!(guest.next().await, Frame::Close { stream: 5 });
        guest.open(max * 5).await;
        guest.data(0, 1).await;
        guest.data(0, 1).await;
        assert_eq!(dialing(), peer::MAX_STREAMS);
        guest.peer.abort();
        let _ = guest.peer.await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(std::sync::Arc::strong_count(&live), 1, "every dial ended");
    }

    #[tokio::test(start_paused = true)]
    async fn a_dial_ends_with_its_stream_or_in_time() {
        let live = std::sync::Arc::new(());
        let count = live.clone();
        let mut guest = Guest::new::<DuplexStream>(move |_, _| {
            let dialing = count.clone();
            Box::pin(async move {
                let _dialing = dialing;
                std::future::pending().await
            })
        });
        guest.open(1).await;
        guest.send(Frame::Close { stream: 1 }).await;
        assert_eq!(guest.next().await, Frame::Close { stream: 1 });
        assert_eq!(std::sync::Arc::strong_count(&live), 2);
        let started = Instant::now();
        guest.open(2).await;
        assert!(matches!(
            guest.next().await,
            Frame::OpenErr { stream: 2, .. }
        ));
        assert!(started.elapsed() <= peer::OPEN_TIMEOUT + Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_close_delivers_what_was_sent_and_lets_a_stalled_target_go() {
        let (mut guest, mut targets) = Guest::with_targets(16);
        guest.open(1).await;
        assert_eq!(guest.next().await, Frame::OpenOk { stream: 1 });
        let mut target = targets.recv().await.unwrap();
        guest.data(1, 1000).await;
        guest.data(1, 1000).await;
        guest.send(Frame::Close { stream: 1 }).await;
        let mut got = vec![];
        timeout(Duration::from_secs(1), target.read_to_end(&mut got))
            .await
            .expect("the target sees the end")
            .unwrap();
        assert_eq!(got.len(), 2000);
        assert_eq!(guest.next().await, Frame::Close { stream: 1 });

        // This one never reads: it is let go all the same.
        guest.open(2).await;
        assert_eq!(guest.next().await, Frame::OpenOk { stream: 2 });
        let mut target = targets.recv().await.unwrap();
        guest.data(2, 1000).await;
        guest.send(Frame::Close { stream: 2 }).await;
        assert_eq!(guest.next().await, Frame::Close { stream: 2 });
        assert!(target.write_all(b"x").await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn an_open_that_cannot_be_served_is_answered() {
        let (mut guest, mut targets) = Guest::with_targets(16);
        // No host, and no port.
        guest.send_raw(vec![1, 0, 0, 0, 3, 0, 80]).await;
        assert!(matches!(
            guest.next().await,
            Frame::OpenErr { stream: 3, .. }
        ));
        guest.send_raw(vec![1, 0, 0, 0, 4]).await;
        assert!(matches!(
            guest.next().await,
            Frame::OpenErr { stream: 4, .. }
        ));
        assert!(targets.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_id_in_use_keeps_its_target() {
        let (mut guest, mut targets) = Guest::with_targets(16);
        guest.open(1).await;
        assert_eq!(guest.next().await, Frame::OpenOk { stream: 1 });
        let mut target = targets.recv().await.unwrap();
        guest.open(1).await;
        assert!(matches!(
            guest.next().await,
            Frame::OpenErr { stream: 1, .. }
        ));
        guest.data(1, 3).await;
        target.read_exact(&mut [0; 3]).await.unwrap();
        // Free again once its target is gone.
        drop(target);
        assert_eq!(guest.next().await, Frame::Close { stream: 1 });
        guest.open(1).await;
        assert_eq!(guest.next().await, Frame::OpenOk { stream: 1 });
    }

    #[tokio::test(start_paused = true)]
    async fn the_peer_ends_when_nothing_reaches_the_guest() {
        let (mut guest, mut targets) = Guest::with_targets(16);
        guest.open(1).await;
        assert_eq!(guest.next().await, Frame::OpenOk { stream: 1 });
        let mut target = targets.recv().await.unwrap();
        // The guest's reading half is gone, its sending half stays.
        drop(guest.from_peer);
        target.write_all(b"x").await.unwrap();
        timeout(Duration::from_secs(5), guest.peer)
            .await
            .expect("the peer ends")
            .unwrap();
        assert!(target.write_all(b"x").await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_still_arrives_from_a_target_that_stopped_reading() {
        let (reads, mut answer) = tokio::io::duplex(16);
        let (writes, unread) = tokio::io::duplex(16);
        drop(unread);
        let target = std::sync::Mutex::new(Some(tokio::io::join(reads, writes)));
        let mut guest = Guest::new(move |_, _| {
            let target = target.lock().unwrap().take().unwrap();
            Box::pin(std::future::ready(Ok(target)))
        });
        guest.open(1).await;
        assert_eq!(guest.next().await, Frame::OpenOk { stream: 1 });
        guest.data(1, 100).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        answer.write_all(b"413").await.unwrap();
        drop(answer);
        let bytes = b"413".to_vec();
        assert_eq!(guest.next().await, Frame::Data { stream: 1, bytes });
        assert_eq!(guest.next().await, Frame::Close { stream: 1 });
    }
}
