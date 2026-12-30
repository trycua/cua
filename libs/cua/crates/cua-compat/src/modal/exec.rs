//! Exec sessions: a process (or an internal operation) whose output the
//! command router serves by byte offset, per file descriptor, to any number
//! of readers and reconnects, and whose stdin takes offset-numbered writes.
//!
//! cua-spacesd numbers stdout, stderr and PTY output in one combined space;
//! Modal's `TaskExecStdioRead` numbers each descriptor from zero. A session
//! splits the combined stream into per-descriptor buffers (the last
//! [`CAP`] bytes of each are kept).

use crate::modal::fstools::StdinSink;
use bytes::Bytes;
use cua_spacesd_client::{Command, ProcessEvent, SpacesdClient, pb};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

/// Output kept per descriptor.
pub const CAP: usize = 64 << 20;
/// Largest output message.
pub const CHUNK: usize = 1 << 20;

pub const STDOUT: usize = 0;
pub const STDERR: usize = 1;

/// A byte stream numbered from zero, of which the tail is kept.
#[derive(Default)]
pub struct OutBuf {
    start: u64,
    data: Vec<u8>,
}

/// Why a read could not be served.
#[derive(Debug, PartialEq, Eq)]
pub enum ReadErr {
    /// The bytes at the offset were dropped; the oldest kept byte is at `start`.
    Evicted { start: u64 },
}

impl OutBuf {
    pub fn total(&self) -> u64 {
        self.start + self.data.len() as u64
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.data.extend_from_slice(bytes);
        if self.data.len() > CAP {
            let drop = self.data.len() - CAP / 2;
            self.data.drain(..drop);
            self.start += drop as u64;
        }
    }

    /// Up to `max` bytes at `offset`; empty when `offset` is the end.
    pub fn slice(&self, offset: u64, max: usize) -> Result<&[u8], ReadErr> {
        if offset < self.start {
            return Err(ReadErr::Evicted { start: self.start });
        }
        let at = (offset - self.start) as usize;
        if at >= self.data.len() {
            return Ok(&[]);
        }
        let end = (at + max).min(self.data.len());
        Ok(&self.data[at..end])
    }
}

/// How an exec ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Exit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub error: Option<String>,
}

impl Exit {
    pub fn code(code: i32) -> Exit {
        Exit {
            code: Some(code),
            ..Default::default()
        }
    }

    /// The wire form: a code, or a signal number.
    pub fn status(&self) -> (Option<i32>, Option<i32>) {
        match (self.code, self.signal) {
            (Some(c), _) => (Some(c), None),
            (None, Some(s)) => (None, Some(s)),
            // Never started: the shell's "cannot execute".
            _ => (Some(127), None),
        }
    }
}

/// One piece of output with the time it arrived (the sandbox's log).
#[derive(Debug, Clone, Copy)]
pub struct LogChunk {
    pub at_ns: u64,
    pub fd: usize,
    pub start: u64,
    pub len: u32,
}

/// Output chunks kept for `Sandbox.logs`.
const LOG_CHUNKS: usize = 100_000;

struct Inner {
    out: [OutBuf; 2],
    exit: Option<Exit>,
    /// How far each descriptor was read, for [`Session::push_paced`].
    seen: [u64; 2],
    generation: u64,
    log: std::collections::VecDeque<LogChunk>,
}

/// One numbered run of input chunks (`SendInputRequest.sequence`).
struct InputWriter {
    id: String,
    /// The last sequence the Space acknowledged.
    applied: u64,
    /// The chunk after it, sent and not acknowledged: the call failed, or
    /// its caller stopped waiting. The Space may have applied it.
    unsettled: Option<Vec<u8>>,
}

impl InputWriter {
    fn new() -> Self {
        Self {
            id: format!("modal-{:016x}", rand::random::<u64>()),
            applied: 0,
            unsettled: None,
        }
    }
}

/// Control of the running process behind a session.
#[derive(Clone)]
pub struct ProcCtl {
    client: SpacesdClient,
    tag: String,
}

impl ProcCtl {
    fn selector(&self) -> pb::ProcessSelector {
        pb::ProcessSelector {
            selector: Some(pb::process_selector::Selector::Tag(self.tag.clone())),
        }
    }

    /// Writes the start of `data` (all of it, unless an earlier call left a
    /// chunk unsettled) and returns how many bytes that settled, which may be
    /// more than `data` holds.
    ///
    /// A number belongs to one chunk until the Space acknowledges it: a retry
    /// sends the same bytes under the same number, so the Space applies them
    /// once. Bytes that do not continue the unsettled chunk cannot take its
    /// number (they could be dropped as a duplicate) nor the one after it (a
    /// gap fails every later write), so they start a new run.
    async fn send_input(
        &self,
        writer: &mut InputWriter,
        pty: bool,
        data: &[u8],
    ) -> Result<usize, tonic::Status> {
        let chunk = match writer.unsettled.take() {
            Some(c) if data.starts_with(&c) || c.starts_with(data) => c,
            Some(_) => {
                *writer = InputWriter::new();
                data.to_vec()
            }
            None => data.to_vec(),
        };
        let sent = chunk.len();
        // Kept before the call: it can be cancelled at any wait.
        writer.unsettled = Some(chunk.clone());
        let input = if pty {
            pb::process_input::Input::Pty(chunk)
        } else {
            pb::process_input::Input::Stdin(chunk)
        };
        let req = pb::SendInputRequest {
            process: Some(self.selector()),
            input: Some(pb::ProcessInput { input: Some(input) }),
            sequence: writer.applied + 1,
            writer_id: writer.id.clone(),
        };
        match self.client.process().send_input(req).await {
            Ok(_) => {
                writer.applied += 1;
                writer.unsettled = None;
                Ok(sent)
            }
            Err(e) => {
                // The chunk itself is refused (it is too large): it was never
                // applied, and a retry in smaller pieces takes its number.
                if matches!(
                    e.code(),
                    tonic::Code::InvalidArgument | tonic::Code::OutOfRange
                ) {
                    writer.unsettled = None;
                }
                Err(e)
            }
        }
    }

    pub async fn close_stdin(&self) -> Result<(), tonic::Status> {
        self.client
            .process()
            .close_stdin(pb::CloseStdinRequest {
                process: Some(self.selector()),
            })
            .await
            .map(|_| ())
    }

    pub async fn signal(&self, signal: pb::Signal, group: bool) -> Result<(), tonic::Status> {
        self.client
            .process()
            .signal_process(pb::SignalProcessRequest {
                process: Some(self.selector()),
                signal: signal as i32,
                process_group: group,
            })
            .await
            .map(|_| ())
    }
}

/// Where a session's stdin goes.
enum Stdin {
    /// A process, plain pipe or PTY.
    Process {
        ctl: ProcCtl,
        pty: bool,
        writer: InputWriter,
    },
    /// An internal operation.
    Internal(StdinSink),
    /// No stdin (the process has /dev/null).
    None,
}

struct StdinState {
    written: u64,
    closed: bool,
}

/// One exec (or a sandbox's entrypoint).
pub struct Session {
    inner: Mutex<Inner>,
    tx: watch::Sender<u64>,
    /// Rung when a reader moved on.
    read_on: tokio::sync::Notify,
    stdin: tokio::sync::Mutex<(Stdin, StdinState)>,
    ctl: Mutex<Option<ProcCtl>>,
    /// The task reading the process's output; ended when the session is finished.
    pump: Mutex<Option<tokio::task::AbortHandle>>,
    /// Descriptors whose output is discarded (`DEVNULL`), by index.
    discard: [bool; 2],
    /// stderr is delivered on stdout (`TASK_EXEC_STDERR_CONFIG_STDOUT`).
    merge_stderr: bool,
    /// A PTY: all output is on stdout.
    pty: bool,
}

pub struct Config {
    pub discard_stdout: bool,
    pub discard_stderr: bool,
    pub merge_stderr: bool,
}

impl Session {
    fn new(ctl: Option<ProcCtl>, stdin: Stdin, cfg: &Config, pty: bool) -> Arc<Session> {
        let (tx, _) = watch::channel(0);
        Arc::new(Session {
            inner: Mutex::new(Inner {
                out: Default::default(),
                exit: None,
                seen: [0; 2],
                generation: 0,
                log: Default::default(),
            }),
            tx,
            read_on: tokio::sync::Notify::new(),
            stdin: tokio::sync::Mutex::new((
                stdin,
                StdinState {
                    written: 0,
                    closed: false,
                },
            )),
            ctl: Mutex::new(ctl),
            pump: Mutex::new(None),
            discard: [cfg.discard_stdout, cfg.discard_stderr],
            merge_stderr: cfg.merge_stderr,
            pty,
        })
    }

    fn bump(&self, g: &mut Inner) {
        g.generation += 1;
        let _ = self.tx.send(g.generation);
    }

    /// Output from the process or operation (`fd`: 0 stdout, 1 stderr).
    pub fn push(&self, fd: usize, bytes: &[u8]) {
        let fd = if self.merge_stderr || self.pty {
            STDOUT
        } else {
            fd
        };
        if self.discard[fd] || bytes.is_empty() {
            return;
        }
        let mut g = self.inner.lock().expect("session");
        let start = g.out[fd].total();
        g.out[fd].push(bytes);
        let at_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        for (i, piece) in bytes.chunks(64 * 1024).enumerate() {
            g.log.push_back(LogChunk {
                at_ns,
                fd,
                start: start + (i * 64 * 1024) as u64,
                len: piece.len() as u32,
            });
        }
        while g.log.len() > LOG_CHUNKS {
            g.log.pop_front();
        }
        self.bump(&mut g);
    }

    /// [`Session::push`] for output larger than what is kept: waits for the
    /// reader rather than drop what it has not read. `false`: the session
    /// ended, nobody wants the rest.
    pub async fn push_paced(&self, fd: usize, bytes: &[u8]) -> bool {
        for piece in bytes.chunks(CHUNK) {
            let mut ended = self.tx.subscribe();
            loop {
                let read_on = self.read_on.notified();
                tokio::pin!(read_on);
                read_on.as_mut().enable();
                {
                    let g = self.inner.lock().expect("session");
                    if g.exit.is_some() {
                        return false;
                    }
                    let total = g.out[fd].total() + piece.len() as u64;
                    if total <= CAP as u64 || total - g.seen[fd] <= CAP as u64 / 2 {
                        break;
                    }
                }
                tokio::select! {
                    _ = read_on => {}
                    r = ended.changed() => if r.is_err() { return false },
                }
            }
            self.push(fd, piece);
        }
        true
    }

    /// The log chunks in `[since_ns, until_ns)` with their bytes (those no
    /// longer retained are skipped).
    pub fn log_between(&self, since_ns: u64, until_ns: u64) -> Vec<(LogChunk, Vec<u8>)> {
        let g = self.inner.lock().expect("session");
        g.log
            .iter()
            .filter(|c| c.at_ns >= since_ns && c.at_ns < until_ns)
            .filter_map(|c| {
                g.out[c.fd]
                    .slice(c.start, c.len as usize)
                    .ok()
                    .map(|b| (*c, b.to_vec()))
            })
            .collect()
    }

    pub fn finish(&self, exit: Exit) {
        {
            let mut g = self.inner.lock().expect("session");
            if g.exit.is_none() {
                g.exit = Some(exit);
            }
            self.bump(&mut g);
        }
        // A finished process needs no connection to its Space: the output
        // stays, the handles that hold the Space's daemon connection go.
        self.ctl.lock().expect("session ctl").take();
        if let Some(p) = self.pump.lock().expect("session pump").take() {
            p.abort();
        }
        if let Ok(mut s) = self.stdin.try_lock()
            && matches!(s.0, Stdin::Process { .. })
        {
            s.0 = Stdin::None;
        }
    }

    pub fn exit(&self) -> Option<Exit> {
        self.inner.lock().expect("session").exit.clone()
    }

    /// Waits for the exit.
    pub async fn wait(&self) -> Exit {
        let mut rx = self.tx.subscribe();
        loop {
            if let Some(e) = self.exit() {
                return e;
            }
            if rx.changed().await.is_err() {
                return self.exit().unwrap_or_default();
            }
        }
    }

    /// The next output at `offset` of `fd`, waiting for it; `Ok(None)` at
    /// the end of a finished stream.
    pub async fn read(&self, fd: usize, offset: u64) -> Result<Option<Bytes>, ReadErr> {
        let mut rx = self.tx.subscribe();
        loop {
            {
                let mut g = self.inner.lock().expect("session");
                if offset > g.seen[fd] {
                    g.seen[fd] = offset.min(g.out[fd].total());
                    self.read_on.notify_waiters();
                }
                let chunk = g.out[fd].slice(offset, CHUNK)?;
                if !chunk.is_empty() {
                    return Ok(Some(Bytes::copy_from_slice(chunk)));
                }
                if g.exit.is_some() {
                    return Ok(None);
                }
            }
            if rx.changed().await.is_err() {
                return Ok(None);
            }
        }
    }

    /// Bytes of `fd` produced so far.
    pub fn total(&self, fd: usize) -> u64 {
        self.inner.lock().expect("session").out[fd].total()
    }

    /// Stdin: a write numbered `offset` (the bytes written before it).
    /// A write that starts before the bytes written is a retry: its
    /// already-written prefix is skipped. One that starts after them is a
    /// gap and fails.
    pub async fn write_stdin(&self, offset: u64, data: &[u8], eof: bool) -> Result<(), StdinErr> {
        let mut g = self.stdin.lock().await;
        let (sink, state) = &mut *g;
        if offset > state.written {
            return Err(StdinErr::Gap {
                expected: state.written,
            });
        }
        let skip = (state.written - offset) as usize;
        if state.closed && skip >= data.len() && eof {
            return Ok(());
        }
        let mut fresh = if skip >= data.len() {
            &[][..]
        } else {
            &data[skip..]
        };
        if state.closed && !fresh.is_empty() {
            return Err(StdinErr::Closed);
        }
        while !fresh.is_empty() {
            let sent = match sink {
                Stdin::Process { ctl, pty, writer } => ctl
                    .send_input(writer, *pty, fresh)
                    .await
                    .map_err(StdinErr::Rpc)?,
                Stdin::Internal(s) => {
                    s.send(Some(Bytes::copy_from_slice(fresh))).await?;
                    fresh.len()
                }
                Stdin::None => return Err(StdinErr::Closed),
            };
            state.written += sent as u64;
            fresh = fresh.get(sent..).unwrap_or_default();
        }
        if eof && !state.closed {
            match sink {
                Stdin::Process { ctl, pty, writer } => {
                    if !*pty {
                        ctl.close_stdin().await.map_err(StdinErr::Rpc)?;
                    } else {
                        // The terminal's EOF.
                        ctl.send_input(writer, true, &[0x04])
                            .await
                            .map_err(StdinErr::Rpc)?;
                    }
                }
                Stdin::Internal(s) => s.send(None).await?,
                Stdin::None => {}
            }
            state.closed = true;
        }
        Ok(())
    }

    pub async fn stdin_status(&self) -> (u64, bool) {
        let g = self.stdin.lock().await;
        (g.1.written, g.1.closed)
    }

    /// Signals the process (not for internal operations).
    pub async fn signal(&self, signal: pb::Signal, group: bool) {
        let ctl = self.ctl.lock().expect("session ctl").clone();
        if let Some(c) = ctl {
            let _ = c.signal(signal, group).await;
        }
    }
}

#[derive(Debug)]
pub enum StdinErr {
    Gap { expected: u64 },
    Closed,
    Rpc(tonic::Status),
    Gone,
}

impl From<crate::modal::fstools::SinkClosed> for StdinErr {
    fn from(_: crate::modal::fstools::SinkClosed) -> Self {
        StdinErr::Gone
    }
}

/// Starts `cmd` in the guest and pumps its output into a new session.
pub async fn start(
    c: &SpacesdClient,
    mut cmd: Command,
    cfg: Config,
) -> Result<Arc<Session>, cua_spacesd_client::Error> {
    let tag = cmd
        .tag
        .clone()
        .unwrap_or_else(|| format!("modal-{}", crate::auth::new_token()));
    cmd.tag = Some(tag.clone());
    let pty = cmd.pty.is_some();
    let has_stdin = cmd.stdin || pty;
    let handle = c.spawn(cmd).await?;
    Ok(from_handle(c, tag, handle, has_stdin, pty, &cfg))
}

/// Attaches to a process that is already running (a restored machine's
/// entrypoint), replaying everything retained.
pub async fn attach(c: &SpacesdClient, tag: &str) -> Option<Arc<Session>> {
    let handle = c
        .attach(
            cua_spacesd_client::ProcessRef::Tag(tag.to_string()),
            cua_spacesd_client::Replay::All,
        )
        .await
        .ok()?;
    let cfg = Config {
        discard_stdout: false,
        discard_stderr: false,
        merge_stderr: false,
    };
    Some(from_handle(c, tag.to_string(), handle, true, false, &cfg))
}

fn from_handle(
    c: &SpacesdClient,
    tag: String,
    mut handle: cua_spacesd_client::ProcessHandle,
    has_stdin: bool,
    pty: bool,
    cfg: &Config,
) -> Arc<Session> {
    let ctl = ProcCtl {
        client: c.clone(),
        tag,
    };
    let stdin = if has_stdin {
        Stdin::Process {
            ctl: ctl.clone(),
            pty,
            writer: InputWriter::new(),
        }
    } else {
        Stdin::None
    };
    let session = Session::new(Some(ctl), stdin, cfg, pty);
    let s = session.clone();
    let pump = tokio::spawn(async move {
        loop {
            match handle.next_event().await {
                Ok(Some(ProcessEvent::Stdout { data, .. })) => s.push(STDOUT, &data),
                Ok(Some(ProcessEvent::Pty { data, .. })) => s.push(STDOUT, &data),
                Ok(Some(ProcessEvent::Stderr { data, .. })) => s.push(STDERR, &data),
                Ok(Some(ProcessEvent::Exit(st))) => {
                    s.finish(Exit {
                        code: st.code,
                        signal: st.signal.map(|g| g as i32),
                        timed_out: st.timed_out,
                        error: st.error,
                    });
                    break;
                }
                Ok(None) => {
                    s.finish(Exit {
                        error: Some("the process's output ended without its exit".into()),
                        ..Default::default()
                    });
                    break;
                }
                Err(e) => {
                    // The link to the guest is gone for good.
                    s.finish(Exit {
                        error: Some(e.to_string()),
                        ..Default::default()
                    });
                    break;
                }
            }
        }
    });
    *session.pump.lock().expect("session pump") = Some(pump.abort_handle());
    session
}

/// A session for an internal operation, with its stdin channel.
pub fn internal(stdin: Option<StdinSink>, cfg: &Config) -> Arc<Session> {
    let sink = stdin.map(Stdin::Internal).unwrap_or(Stdin::None);
    Session::new(None, sink, cfg, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outbuf_keeps_the_tail_and_reports_eviction() {
        let mut b = OutBuf::default();
        b.push(b"hello");
        assert_eq!(b.total(), 5);
        assert_eq!(b.slice(0, 3).unwrap(), b"hel");
        assert_eq!(b.slice(3, 10).unwrap(), b"lo");
        assert_eq!(b.slice(5, 10).unwrap(), b"");
        let big = vec![7u8; CAP];
        b.push(&big);
        assert_eq!(b.total(), (CAP + 5) as u64);
        assert!(matches!(b.slice(0, 1), Err(ReadErr::Evicted { .. })));
        assert!(!b.slice(b.total() - 10, 100).unwrap().is_empty());
    }

    #[tokio::test]
    async fn readers_see_every_byte_once_and_the_end() {
        let s = internal(
            None,
            &Config {
                discard_stdout: false,
                discard_stderr: false,
                merge_stderr: false,
            },
        );
        let r = {
            let s = s.clone();
            tokio::spawn(async move {
                let mut off = 0u64;
                let mut got = Vec::new();
                while let Some(c) = s.read(STDOUT, off).await.unwrap() {
                    off += c.len() as u64;
                    got.extend_from_slice(&c);
                }
                got
            })
        };
        s.push(STDOUT, b"ab");
        tokio::task::yield_now().await;
        s.push(STDOUT, b"cd");
        s.finish(Exit::code(3));
        assert_eq!(r.await.unwrap(), b"abcd");
        assert_eq!(s.wait().await, Exit::code(3));
        // A late reader still gets everything, from any offset.
        assert_eq!(&s.read(STDOUT, 1).await.unwrap().unwrap()[..], b"bcd");
    }

    /// Output several times what is kept reaches a reader whole.
    #[tokio::test]
    async fn paced_output_waits_for_its_reader() {
        let cfg = Config {
            discard_stdout: false,
            discard_stderr: false,
            merge_stderr: false,
        };
        let s = internal(None, &cfg);
        let size = 2 * CAP + CAP / 2;
        let w = {
            let s = s.clone();
            tokio::spawn(async move {
                let ok = s.push_paced(STDOUT, &vec![7u8; size]).await;
                s.finish(Exit::code(0));
                ok
            })
        };
        let mut off = 0u64;
        while let Some(c) = s.read(STDOUT, off).await.expect("nothing was dropped") {
            off += c.len() as u64;
        }
        assert_eq!(off, size as u64);
        assert!(w.await.unwrap());

        // Nobody reads, and the session ends: the writer does not hang.
        let s = internal(None, &cfg);
        let w = {
            let s = s.clone();
            tokio::spawn(async move { s.push_paced(STDOUT, &vec![7u8; 2 * CAP]).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        s.finish(Exit::code(1));
        assert!(!w.await.unwrap());
    }

    #[tokio::test]
    async fn stderr_merges_into_stdout_when_asked() {
        let s = internal(
            None,
            &Config {
                discard_stdout: false,
                discard_stderr: false,
                merge_stderr: true,
            },
        );
        s.push(STDOUT, b"o");
        s.push(STDERR, b"e");
        s.finish(Exit::code(0));
        assert_eq!(s.total(STDOUT), 2);
        assert_eq!(s.total(STDERR), 0);
    }

    /// `cat` in a mock Space, with stdin.
    async fn cat() -> (cua_spacesd_client::testing::MockServer, Arc<Session>) {
        use cua_spacesd_client::testing::{MockAuth, MockServer};
        let space = MockServer::start(MockAuth::default()).await;
        let opts = cua_spacesd_client::ConnectOptions::parse(&space.url()).unwrap();
        let client = SpacesdClient::connect(opts).await.unwrap();
        let cfg = Config {
            discard_stdout: false,
            discard_stderr: false,
            merge_stderr: false,
        };
        let s = start(&client, Command::new("cat").stdin(true), cfg)
            .await
            .unwrap();
        (space, s)
    }

    /// Everything the process wrote until it ended.
    async fn output(s: &Session) -> String {
        let mut got = Vec::new();
        while let Some(c) = s.read(STDOUT, got.len() as u64).await.unwrap() {
            got.extend_from_slice(&c);
        }
        String::from_utf8(got).unwrap()
    }

    /// A write the Space never got leaves no gap in the numbering, whether
    /// the client retries it or goes on with other bytes.
    #[tokio::test]
    async fn a_failed_stdin_write_does_not_block_later_ones() {
        use tonic::Code;
        for (code, next) in [
            (Code::Unavailable, "two "),
            (Code::Unavailable, "other "),
            (Code::InvalidArgument, "two "),
            (Code::InvalidArgument, "tw"),
        ] {
            let (space, s) = cat().await;
            s.write_stdin(0, b"one ", false).await.unwrap();
            space.state.fail_next_inputs([code]);
            let failed = s.write_stdin(4, b"two ", false).await;
            assert!(matches!(failed, Err(StdinErr::Rpc(_))), "{failed:?}");
            assert_eq!(s.stdin_status().await, (4, false));

            s.write_stdin(4, next.as_bytes(), false).await.unwrap();
            let (written, _) = s.stdin_status().await;
            assert_eq!(written, 4 + next.len() as u64, "{code:?} {next:?}");
            s.write_stdin(written, b"three", true).await.unwrap();
            assert_eq!(output(&s).await, format!("one {next}three"), "{code:?}");
        }
    }

    /// A write whose reply was lost is in the process already: the retry the
    /// client makes at the same offset, cut anyhow, does not write it twice
    /// or drop what follows it.
    #[tokio::test]
    async fn a_retried_stdin_write_is_applied_once() {
        for retry in ["two ", "two three ", "tw"] {
            let (space, s) = cat().await;
            s.write_stdin(0, b"one ", false).await.unwrap();
            space
                .state
                .lose_input_replies
                .store(1, std::sync::atomic::Ordering::SeqCst);
            s.write_stdin(4, b"two ", false).await.unwrap_err();

            s.write_stdin(4, retry.as_bytes(), false).await.unwrap();
            let rest = b"one two three four";
            let (written, _) = s.stdin_status().await;
            s.write_stdin(written, &rest[written as usize..], true)
                .await
                .unwrap();
            assert_eq!(output(&s).await, "one two three four", "{retry:?}");
        }
    }
}
