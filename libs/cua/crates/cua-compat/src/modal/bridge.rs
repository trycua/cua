//! The host side of the Function container bridge (`_cua_bridge.py`).
//!
//! A Function container is a Space running Modal's own entrypoint, which
//! dials the gateway. Rather than give the Space a route to the host's
//! network, the entrypoint runs under a small script whose stdin and stdout
//! carry framed connections: the script listens on the guest's loopback, and
//! this side connects each one to the gateway's own API address and to
//! nothing else. The script also reports the entrypoint's output and exit.

use crate::modal::containers::LogSink;
use bytes::{Buf, Bytes, BytesMut};
use cua_proto::env::v1 as pb;
use cua_spaces::lines::LineSplitter;
use cua_spacesd_client::{ProcessEvent, ProcessHandle, SpacesdClient};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{Semaphore, mpsc};

/// The guest side, placed at `/__modal/_cua_bridge.py`.
pub const SCRIPT: &str = include_str!("_cua_bridge.py");

const OPEN: u8 = 1;
const DATA: u8 = 2;
const CLOSE: u8 = 3;
const LOG: u8 = 4;
const EXIT: u8 = 5;
const ACK: u8 = 6;

/// The most bytes in a piece of a connection or of the output.
const PIECE: usize = 64 << 10;

/// The largest frame taken from the guest: a piece of output and which it is.
const MAX_FRAME: usize = PIECE + 1;

/// Frames of one connection the guest may have sent without an ACK, as in the
/// script. Guest code that sends more than a slow connection takes would
/// otherwise pile it up in this process, which every sandbox shares.
const WINDOW: usize = 8;

/// Frames and output waiting to go one step on, either way. A full queue makes
/// what fills it wait.
const QUEUE: usize = 16;

/// Most connections one container has open to the gateway. The code in it
/// picks how many it asks for, and each takes sockets of this process, which
/// every sandbox shares.
const MAX_CONNECTIONS: usize = 128;

#[derive(Debug, PartialEq, Eq)]
pub struct FrameTooLarge(pub usize);

/// One frame: type, connection, payload length (big endian), payload.
pub fn frame(kind: u8, conn: u32, payload: &[u8]) -> Bytes {
    let mut b = BytesMut::with_capacity(9 + payload.len());
    b.extend_from_slice(&[kind]);
    b.extend_from_slice(&conn.to_be_bytes());
    b.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    b.extend_from_slice(payload);
    b.freeze()
}

/// Splits a byte stream into frames.
#[derive(Default)]
pub struct Decoder {
    buf: BytesMut,
}

impl Decoder {
    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// The next whole frame. One larger than the guest script ever sends
    /// is an error: it would otherwise be collected without end.
    pub fn next_frame(&mut self) -> Result<Option<(u8, u32, Bytes)>, FrameTooLarge> {
        if self.buf.len() < 9 {
            return Ok(None);
        }
        let kind = self.buf[0];
        let conn = u32::from_be_bytes([self.buf[1], self.buf[2], self.buf[3], self.buf[4]]);
        let len = u32::from_be_bytes([self.buf[5], self.buf[6], self.buf[7], self.buf[8]]) as usize;
        if len > MAX_FRAME {
            return Err(FrameTooLarge(len));
        }
        if self.buf.len() < 9 + len {
            return Ok(None);
        }
        self.buf.advance(9);
        Ok(Some((kind, conn, self.buf.split_to(len).freeze())))
    }
}

/// What the bridge process produced.
pub enum Out {
    /// Standard output (the frames).
    Stdout(Bytes),
    /// Standard error (the script's own diagnostics).
    Stderr(Bytes),
    /// The process ended with this status.
    Exit(Option<i32>),
    /// Output was lost on the way (cua-spacesd keeps only so much for a reader
    /// that is behind): what follows is no frame.
    Lost,
}

/// Runs the bridge on a guest process until it ends; the entrypoint's exit
/// code (`None`: lost).
pub async fn run(
    client: SpacesdClient,
    mut handle: ProcessHandle,
    api: String,
    logs: LogSink,
) -> Option<i32> {
    let pid = handle.pid();
    let (out_tx, mut out_rx) = mpsc::channel::<Out>(QUEUE);
    let (in_tx, mut in_rx) = mpsc::channel::<Bytes>(QUEUE);
    // Frames to the guest are written to the process's stdin in order.
    let writer = tokio::spawn(async move {
        let writer_id = format!("bridge-{pid}");
        let mut seq = 0u64;
        while let Some(b) = in_rx.recv().await {
            let mut b = b.to_vec();
            // What waits already goes along: an ACK is a few bytes.
            while b.len() < PIECE
                && let Ok(more) = in_rx.try_recv()
            {
                b.extend_from_slice(&more);
            }
            seq += 1;
            let req = pb::SendInputRequest {
                process: Some(pb::ProcessSelector {
                    selector: Some(pb::process_selector::Selector::Pid(pid)),
                }),
                input: Some(pb::ProcessInput {
                    input: Some(pb::process_input::Input::Stdin(b)),
                }),
                sequence: seq,
                writer_id: writer_id.clone(),
            };
            if client.process().send_input(req).await.is_err() {
                return;
            }
        }
    });
    let events = tokio::spawn(async move {
        let mut seen = 0;
        loop {
            let out = match handle.next_event().await {
                Ok(Some(
                    ProcessEvent::Stdout { offset, .. } | ProcessEvent::Stderr { offset, .. },
                )) if offset != seen => Out::Lost,
                Ok(Some(ProcessEvent::Stdout { data, .. })) => {
                    seen += data.len() as u64;
                    Out::Stdout(data)
                }
                Ok(Some(ProcessEvent::Stderr { data, .. })) => {
                    seen += data.len() as u64;
                    Out::Stderr(data)
                }
                Ok(Some(ProcessEvent::Pty { .. })) => continue,
                Ok(Some(ProcessEvent::Exit(st))) => Out::Exit(st.code.or(Some(137))),
                Ok(None) | Err(_) => Out::Exit(None),
            };
            let last = matches!(out, Out::Exit(_) | Out::Lost);
            if out_tx.send(out).await.is_err() || last {
                return;
            }
        }
    });
    let code = serve(&mut out_rx, in_tx, api, logs).await;
    events.abort();
    writer.abort();
    code
}

/// The bridge protocol over channels: `out` is what the process printed, `to_guest`
/// what is written to its stdin.
pub async fn serve(
    out: &mut mpsc::Receiver<Out>,
    to_guest: mpsc::Sender<Bytes>,
    api: String,
    logs: LogSink,
) -> Option<i32> {
    let mut dec = Decoder::default();
    let mut conns: HashMap<u32, mpsc::Sender<Bytes>> = HashMap::new();
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let mut lines = [LineSplitter::default(), LineSplitter::default()];
    let mut entry_exit: Option<i32> = None;
    let mut bridge_exit: Option<i32> = None;
    'bridge: while let Some(ev) = out.recv().await {
        match ev {
            Out::Stdout(data) => {
                dec.push(&data);
                loop {
                    let (kind, conn, payload) = match dec.next_frame() {
                        Ok(Some(f)) => f,
                        Ok(None) => break,
                        Err(FrameTooLarge(n)) => {
                            logs(
                                1,
                                &format!("the container bridge sent a frame of {n} bytes\n"),
                            );
                            break 'bridge;
                        }
                    };
                    match kind {
                        OPEN => {
                            let Ok(slot) = slots.clone().try_acquire_owned() else {
                                let _ = to_guest.send(frame(CLOSE, conn, &[])).await;
                                continue;
                            };
                            // The ones the gateway ended: the guest does not
                            // close those again.
                            conns.retain(|_, tx| !tx.is_closed());
                            let (tx, rx) = mpsc::channel(WINDOW);
                            conns.insert(conn, tx);
                            let relay = connection(conn, rx, api.clone(), to_guest.clone());
                            tokio::spawn(async move {
                                relay.await;
                                drop(slot);
                            });
                        }
                        DATA => {
                            // More than the script ever sends unasked: the
                            // connection ends, the others go on.
                            if let Some(tx) = conns.get(&conn)
                                && let Err(TrySendError::Full(_)) = tx.try_send(payload)
                            {
                                conns.remove(&conn);
                                let _ = to_guest.send(frame(CLOSE, conn, &[])).await;
                            }
                        }
                        CLOSE => {
                            conns.remove(&conn);
                        }
                        LOG if !payload.is_empty() => {
                            let fd = usize::from(payload[0] == 1);
                            for line in lines[fd].push(&payload[1..]) {
                                logs(fd, &line);
                            }
                            let _ = to_guest.send(frame(ACK, 0, &[])).await;
                        }
                        EXIT if payload.len() == 4 => {
                            entry_exit = Some(i32::from_be_bytes([
                                payload[0], payload[1], payload[2], payload[3],
                            ]));
                        }
                        _ => {}
                    }
                }
            }
            // The bridge's own stderr (a traceback, for one) is the container's log.
            Out::Stderr(data) => {
                for line in lines[1].push(&data) {
                    logs(1, &line);
                }
            }
            Out::Exit(code) => {
                bridge_exit = code;
                break;
            }
            Out::Lost => {
                logs(1, "the container bridge fell behind and lost output\n");
                break;
            }
        }
    }
    for (fd, rest) in lines.iter_mut().enumerate() {
        if let Some(line) = rest.end() {
            logs(fd, &line);
        }
    }
    // The entrypoint's own code wins; a bridge that died without one lost it.
    entry_exit.or(bridge_exit.filter(|c| *c != 0))
}

/// One guest connection, relayed to the gateway's API address until either
/// side ends it (`rx` closes when the guest does).
async fn connection(id: u32, mut rx: mpsc::Receiver<Bytes>, api: String, out: mpsc::Sender<Bytes>) {
    let Ok(sock) = TcpStream::connect(&api).await else {
        let _ = out.send(frame(CLOSE, id, &[])).await;
        return;
    };
    let _ = sock.set_nodelay(true);
    let (mut r, mut w) = sock.into_split();
    let acks = out.clone();
    let up = tokio::spawn(async move {
        while let Some(b) = rx.recv().await {
            if w.write_all(&b).await.is_err() || acks.send(frame(ACK, id, &[])).await.is_err() {
                return;
            }
        }
        let _ = w.shutdown().await;
    });
    let mut buf = vec![0u8; PIECE];
    loop {
        match r.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if out.send(frame(DATA, id, &buf[..n])).await.is_err() {
                    break;
                }
            }
        }
    }
    let _ = out.send(frame(CLOSE, id, &[])).await;
    up.abort();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_across_arbitrary_splits() {
        let mut all = Vec::new();
        for (k, c, p) in [
            (OPEN, 1u32, &b""[..]),
            (DATA, 1, b"hello"),
            (LOG, 0, b"\x01err"),
            (CLOSE, 7, b""),
        ] {
            all.extend_from_slice(&frame(k, c, p));
        }
        for step in [1usize, 2, 3, 7, 64] {
            let mut d = Decoder::default();
            let mut got = Vec::new();
            for chunk in all.chunks(step) {
                d.push(chunk);
                while let Some(f) = d.next_frame().unwrap() {
                    got.push(f);
                }
            }
            assert_eq!(got.len(), 4, "step {step}");
            assert_eq!(got[1], (DATA, 1, Bytes::from_static(b"hello")));
            assert_eq!(got[3].1, 7);
        }
    }

    #[tokio::test]
    async fn an_oversized_frame_ends_the_bridge() {
        let (tx, mut rx) = mpsc::channel(1);
        let (to_guest, _guest) = mpsc::channel(1);
        let mut head = vec![DATA, 0, 0, 0, 1];
        head.extend_from_slice(&u32::MAX.to_be_bytes());
        tx.send(Out::Stdout(head.into())).await.unwrap();
        let logs: LogSink = std::sync::Arc::new(|_, _| {});
        let end = serve(&mut rx, to_guest, "127.0.0.1:1".into(), logs);
        let code = tokio::time::timeout(std::time::Duration::from_secs(5), end).await;
        assert_eq!(code.expect("the bridge ended"), None);
    }

    /// Code in a container cannot use up the sockets of the gateway.
    #[tokio::test]
    async fn a_container_has_a_bounded_number_of_connections() {
        const ACCEPTED: u32 = 40;
        const OPENED: u32 = 160;
        let gw = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = gw.local_addr().unwrap().to_string();
        let (tx, mut rx) = mpsc::channel(OPENED as usize);
        let (to_guest, mut guest) = mpsc::channel(OPENED as usize);
        let open = |conn| tx.try_send(Out::Stdout(frame(OPEN, conn, &[]))).unwrap();
        let logs: LogSink = std::sync::Arc::new(|_, _| {});
        let bridge = tokio::spawn(async move { serve(&mut rx, to_guest, api, logs).await });
        // The gateway keeps every connection it gets. It accepts some first:
        // the system refuses connections past 128 that wait to be accepted,
        // which is not the limit tested here.
        let mut kept = Vec::new();
        for conn in 0..ACCEPTED {
            open(conn);
            kept.push(gw.accept().await.unwrap());
        }
        (ACCEPTED..OPENED).for_each(open);
        // The ones past the limit are closed at once.
        let wait = std::time::Duration::from_secs(5);
        for conn in 128..OPENED {
            let got = tokio::time::timeout(wait, guest.recv()).await;
            assert_eq!(got.expect("refused"), Some(frame(CLOSE, conn, &[])));
        }
        assert!(guest.try_recv().is_err());
        tx.send(Out::Exit(Some(0))).await.unwrap();
        bridge.await.unwrap();
        drop((gw, kept));
    }

    /// A guest that sends without waiting for an ACK to a connection that does
    /// not take it loses that connection, not this process's memory; the rest
    /// of the container goes on.
    #[tokio::test]
    async fn a_connection_sent_more_than_its_window_is_closed() {
        let gw = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = gw.local_addr().unwrap().to_string();
        let (tx, mut rx) = mpsc::channel(QUEUE);
        let (to_guest, mut guest) = mpsc::channel(4096);
        let (logged, mut lines) = mpsc::unbounded_channel();
        let logs: LogSink = std::sync::Arc::new(move |_, l| logged.send(l.to_string()).unwrap());
        let bridge = tokio::spawn(async move { serve(&mut rx, to_guest, api, logs).await });
        let send = |f| tx.send(Out::Stdout(f));
        send(frame(OPEN, 1, &[])).await.unwrap();
        // Accepted and never read: only the sockets' buffers take any.
        let _kept = gw.accept().await.unwrap();
        for _ in 0..1024 {
            send(frame(DATA, 1, &vec![0; PIECE])).await.unwrap();
        }
        send(frame(LOG, 0, b"\0still here\n")).await.unwrap();
        let wait = std::time::Duration::from_secs(10);
        let line = tokio::time::timeout(wait, lines.recv()).await.unwrap();
        assert_eq!(line.as_deref(), Some("still here\n"));
        let mut closed = false;
        while let Ok(f) = guest.try_recv() {
            closed |= f == frame(CLOSE, 1, &[]);
        }
        assert!(closed, "all of it was taken in");
        tx.send(Out::Exit(Some(0))).await.unwrap();
        bridge.await.unwrap();
    }

    /// A guest that asks for data and does not take it holds up the sender.
    #[tokio::test]
    async fn what_the_guest_does_not_take_is_not_piled_up() {
        let gw = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = gw.local_addr().unwrap().to_string();
        let (tx, mut rx) = mpsc::channel(QUEUE);
        let (to_guest, _guest) = mpsc::channel(QUEUE);
        let logs: LogSink = std::sync::Arc::new(|_, _| {});
        let bridge = tokio::spawn(async move { serve(&mut rx, to_guest, api, logs).await });
        tx.send(Out::Stdout(frame(OPEN, 1, &[]))).await.unwrap();
        let (mut s, _) = gw.accept().await.unwrap();
        let mut sent = 0;
        let piece = vec![0u8; PIECE];
        let wait = std::time::Duration::from_secs(1);
        while let Ok(n) = tokio::time::timeout(wait, s.write(&piece)).await {
            sent += n.unwrap();
            assert!(sent < 64 << 20, "it was taken in without end");
        }
        bridge.abort();
    }

    /// Output is read in pieces that end anywhere, also inside a character.
    #[tokio::test]
    async fn a_character_split_between_log_frames_stays_whole() {
        let text = "caf\u{e9} \u{65e5}\u{672c} \u{1f600}\n";
        let (tx, mut rx) = mpsc::channel(QUEUE);
        let (to_guest, _guest) = mpsc::channel(4096);
        let (logged, mut lines) = mpsc::unbounded_channel();
        let logs: LogSink = std::sync::Arc::new(move |fd, l| {
            logged.send((fd, l.to_string())).unwrap();
        });
        let bridge =
            tokio::spawn(async move { serve(&mut rx, to_guest, "127.0.0.1:1".into(), logs).await });
        // One byte at a time, both streams in turn.
        for b in text.bytes() {
            for fd in [0, 1] {
                let f = frame(LOG, 0, &[fd, b]);
                tx.send(Out::Stdout(f)).await.unwrap();
            }
        }
        tx.send(Out::Exit(Some(0))).await.unwrap();
        bridge.await.unwrap();
        for fd in [0, 1] {
            assert_eq!(lines.recv().await, Some((fd, text.to_string())));
        }
        assert_eq!(lines.recv().await, None);
    }

    /// The real guest script, run as a local process, against `serve`: a
    /// connection to its port reaches the "gateway" (an echo server here),
    /// its entrypoint's output arrives as log lines, and its exit code is
    /// returned.
    #[tokio::test]
    async fn the_guest_script_relays_connections_output_and_exit() {
        use std::sync::{Arc, Mutex};
        use tokio::io::AsyncReadExt as _;
        let py = std::env::var("CUA_MODAL_LOCAL_RUNTIME").ok().or_else(|| {
            ["python3", "python"]
                .into_iter()
                .find(|p| {
                    std::process::Command::new(p)
                        .arg("--version")
                        .output()
                        .is_ok()
                })
                .map(String::from)
        });
        let Some(py) = py else {
            eprintln!("no python: skipped");
            return;
        };
        // The "gateway": echoes what it reads, upper-cased.
        let gw = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = gw.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = gw.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    loop {
                        match s.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => {
                                let up = buf[..n].to_ascii_uppercase();
                                if s.write_all(&up).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                });
            }
        });
        let free = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let dir = std::env::temp_dir().join(format!("cua-bridge-test-{free}"));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("_cua_bridge.py");
        std::fs::write(&script, SCRIPT).unwrap();
        // The "entrypoint": talks to the bridge's port, sends and prints many
        // windows' worth, exits 3.
        let prog = format!(
            "import socket,sys,threading; s=socket.create_connection(('127.0.0.1',{free}),timeout=10); s.sendall(b'ping'); print('got', s.recv(10).decode()); n=4<<20; threading.Thread(target=s.sendall,args=(b'x'*n,)).start(); got=0\nwhile got<n: got+=len(s.recv(65536))\nprint('echoed', got); print(('y'*99+'\\n')*20000, end=''); print('to stderr', file=sys.stderr); sys.exit(3)"
        );
        let mut child = tokio::process::Command::new(&py)
            .arg(&script)
            .args(["--port", &free.to_string(), "--", &py, "-c", &prog])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let (out_tx, mut out_rx) = mpsc::channel(QUEUE);
        let (in_tx, mut in_rx) = mpsc::channel::<Bytes>(QUEUE);
        let tx = out_tx.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            loop {
                match stdout.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => {
                        let _ = tx
                            .send(Out::Stdout(Bytes::copy_from_slice(&buf[..n])))
                            .await;
                    }
                }
            }
        });
        tokio::spawn(async move {
            while let Some(b) = in_rx.recv().await {
                if stdin.write_all(&b).await.is_err() {
                    return;
                }
            }
        });
        let waiter = tokio::spawn(async move {
            let st = child.wait().await.unwrap();
            let _ = out_tx.send(Out::Exit(st.code())).await;
        });
        let lines: Arc<Mutex<Vec<(usize, String)>>> = Arc::default();
        let sink = lines.clone();
        let logs: LogSink = Arc::new(move |fd, l| sink.lock().unwrap().push((fd, l.to_string())));
        let code = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            serve(&mut out_rx, in_tx, api, logs),
        )
        .await
        .expect("the bridge finished");
        waiter.abort();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(code, Some(3), "the entrypoint's exit code");
        let got = lines.lock().unwrap().clone();
        assert!(got.contains(&(0, "got PING\n".to_string())), "{got:?}");
        assert!(got.contains(&(1, "to stderr\n".to_string())), "{got:?}");
        assert!(got.contains(&(0, format!("echoed {}\n", 4 << 20))));
        let printed = got.iter().filter(|(_, l)| l.starts_with("yyy"));
        assert_eq!(printed.count(), 20_000, "no output is lost");
    }

    #[test]
    fn the_guest_script_speaks_the_same_frames() {
        assert!(SCRIPT.contains("HDR = struct.Struct(\"!BII\")"));
        assert!(SCRIPT.contains("OPEN, DATA, CLOSE, LOG, EXIT, ACK = 1, 2, 3, 4, 5, 6"));
        assert!(SCRIPT.contains(&format!("\nWINDOW = {WINDOW}\n")));
    }
}
