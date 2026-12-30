//! The host side of the guest init's protocol ([`cua_microvm_init`]): over
//! Firecracker's vsock Unix socket (`CONNECT <port>`), or, for a guest with
//! no vsock (QEMU on Windows), over a loopback TCP port its user-mode network
//! forwards to the init, past an `AUTH <key>` line; then one JSON request per
//! connection.

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use cua_microvm_init::{ExecFrame, Reply, Request};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::error::{Result, VmmError};
use crate::exec::{
    ExecChunk, ExecOutput, ExecRequest, GuestExec, MAX_COLLECTED_OUTPUT, collect_output,
};

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

/// The longest line the init may answer with. Its replies are short and it
/// reads a command's output 32 KiB at a time (44 KiB in base64), so a longer
/// one is not the init's: whoever controls the guest must not make the host
/// buffer without end.
const MAX_LINE: usize = 1 << 20;

/// How long a command's connection to the init may take.
const CONNECT_LIMIT: Duration = Duration::from_secs(30);

/// How long after a command's timeout the host still waits for the guest,
/// which stops the command itself and then sends what is left of its output
/// (up to about 6 s, `cua_microvm_init::exec`).
const TIMEOUT_GRACE: Duration = Duration::from_secs(10);

/// Reads one line into `line` (emptied first; without its newline), and
/// whether there was one: `false` at the end of the stream.
async fn read_line(r: &mut (impl AsyncBufRead + Unpin), line: &mut Vec<u8>) -> Result<bool> {
    line.clear();
    let n = r.take(MAX_LINE as u64 + 1).read_until(b'\n', line).await?;
    if line.last() == Some(&b'\n') {
        line.pop();
    } else if line.len() > MAX_LINE {
        return Err(VmmError::other(format!(
            "guest init: output too large: a line of more than {MAX_LINE} bytes"
        )));
    }
    Ok(n > 0)
}

/// A byte stream to the init.
pub trait Io: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin> Io for T {}

type Conn = BufReader<Box<dyn Io>>;

/// How the host reaches the init.
#[derive(Clone, Debug)]
enum Link {
    /// Firecracker's vsock Unix socket.
    Vsock(PathBuf),
    /// A loopback TCP port, and the key the init asks for.
    Tcp { addr: String, key: String },
}

/// The guest init of one VM.
#[derive(Clone, Debug)]
pub struct Agent {
    link: Link,
}

impl Agent {
    /// The init of a VM with a vsock socket at `sock`.
    pub fn new(sock: impl Into<PathBuf>) -> Self {
        Self {
            link: Link::Vsock(sock.into()),
        }
    }

    /// The init of a VM whose network forwards `addr` (`127.0.0.1:port`) to it.
    pub fn tcp(addr: impl Into<String>, key: impl Into<String>) -> Self {
        Self {
            link: Link::Tcp {
                addr: addr.into(),
                key: key.into(),
            },
        }
    }

    pub fn path(&self) -> &Path {
        match &self.link {
            Link::Vsock(p) => p,
            Link::Tcp { .. } => Path::new(""),
        }
    }

    /// One connection to the init, past its handshake.
    async fn connect(&self) -> Result<Conn> {
        match &self.link {
            Link::Vsock(sock) => {
                let mut s = super::connect_unix(sock)
                    .await
                    .map_err(|e| VmmError::other(format!("vsock {}: {e}", sock.display())))?;
                s.write_all(format!("CONNECT {}\n", cua_microvm_init::PORT).as_bytes())
                    .await?;
                let mut r: Conn = BufReader::new(Box::new(s));
                let mut line = Vec::new();
                read_line(&mut r, &mut line).await?;
                if !line.starts_with(b"OK ") {
                    return Err(VmmError::other(format!(
                        "the guest init is not listening yet ({})",
                        crate::exec::tail(String::from_utf8_lossy(&line).trim(), 200)
                    )));
                }
                Ok(r)
            }
            Link::Tcp { addr, key } => {
                let mut s = tokio::net::TcpStream::connect(addr)
                    .await
                    .map_err(|e| VmmError::other(format!("guest agent {addr}: {e}")))?;
                s.set_nodelay(true).ok();
                s.write_all(format!("AUTH {key}\n").as_bytes()).await?;
                Ok(BufReader::new(Box::new(s)))
            }
        }
    }

    async fn send(r: &mut Conn, req: &Request) -> Result<()> {
        let mut b = serde_json::to_vec(req)?;
        b.push(b'\n');
        r.get_mut().write_all(&b).await?;
        Ok(())
    }

    /// Sends `req` and reads its [`Reply`] (within `timeout`).
    pub async fn request(&self, req: &Request, timeout: Duration) -> Result<Reply> {
        let fut = async {
            let mut r = self.connect().await?;
            Self::send(&mut r, req).await?;
            let mut line = Vec::new();
            if !read_line(&mut r, &mut line).await? {
                return Err(VmmError::other("the guest init closed the connection"));
            }
            let reply: Reply = serde_json::from_slice(&line)?;
            if !reply.ok {
                return Err(VmmError::other(format!(
                    "guest init: {}",
                    reply.error.clone().unwrap_or_default()
                )));
            }
            Ok(reply)
        };
        tokio::time::timeout(timeout, fut)
            .await
            .map_err(|_| VmmError::other(format!("guest init: no answer within {timeout:?}")))?
    }

    /// Waits until the init answers a ping (it starts listening right
    /// after it mounts the root), polling every few milliseconds.
    pub async fn wait(&self, timeout: Duration, alive: impl Fn() -> bool) -> Result<Reply> {
        let deadline = tokio::time::Instant::now() + timeout;
        // A TCP link goes through the VM's user-mode network, which holds a
        // connection to a guest that is not listening yet until it times out (seconds):
        // ask again soon, so the first answer is not up to 2 s late.
        let attempt = match self.link {
            Link::Tcp { .. } => Duration::from_millis(250),
            Link::Vsock(_) => Duration::from_secs(2),
        };
        loop {
            let last = match self.request(&Request::Ping, attempt).await {
                Ok(r) => return Ok(r),
                Err(e) => e.to_string(),
            };
            if !alive() {
                return Err(VmmError::other(format!(
                    "the microVM exited before its init answered ({last})"
                )));
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(VmmError::other(format!(
                    "the microVM's init did not answer within {timeout:?} ({last})"
                )));
            }
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
    }

    /// Whether a TCP port listens in the guest.
    pub async fn listening(&self, port: u16) -> Result<bool> {
        Ok(self
            .request(&Request::Listening { port }, Duration::from_secs(5))
            .await?
            .listening
            .unwrap_or(false))
    }

    /// Runs `req`, forwarding output to `sink`; returns the exit code. The
    /// guest stops the command at its timeout; one that does not (it hangs,
    /// is paused, or is not the init's any more) is given up on soon after.
    pub async fn exec(
        &self,
        req: ExecRequest,
        sink: tokio::sync::mpsc::Sender<ExecChunk>,
    ) -> Result<i64> {
        let timeout = req.timeout;
        let run = self.exec_unbounded(req, sink);
        let Some(limit) = timeout.and_then(|t| t.checked_add(TIMEOUT_GRACE)) else {
            return run.await;
        };
        tokio::time::timeout(limit, run)
            .await
            .map_err(|_| VmmError::Timeout {
                name: "guest exec".into(),
                secs: limit.as_secs(),
                detail: "the guest did not end the command at its timeout".into(),
            })?
    }

    async fn exec_unbounded(
        &self,
        req: ExecRequest,
        sink: tokio::sync::mpsc::Sender<ExecChunk>,
    ) -> Result<i64> {
        let wire = cua_microvm_init::Exec {
            script: req.script,
            env: req.env,
            stdin: req.stdin.map(|b| B64.encode(b)),
            user: req.user,
            timeout_ms: req.timeout.map(|t| t.as_millis() as u64),
        };
        let mut r = tokio::time::timeout(CONNECT_LIMIT, self.connect())
            .await
            .map_err(|_| VmmError::Timeout {
                name: "guest exec".into(),
                secs: CONNECT_LIMIT.as_secs(),
                detail: "the guest init did not take the connection".into(),
            })??;
        Self::send(&mut r, &Request::Exec(wire)).await?;
        let mut line = Vec::new();
        loop {
            if !read_line(&mut r, &mut line).await? {
                return Err(VmmError::other(
                    "the guest closed the exec stream before the command exited",
                ));
            }
            match serde_json::from_slice::<ExecFrame>(&line)? {
                ExecFrame::Stdout(d) => {
                    let _ = sink
                        .send(ExecChunk::Stdout(B64.decode(d).unwrap_or_default()))
                        .await;
                }
                ExecFrame::Stderr(d) => {
                    let _ = sink
                        .send(ExecChunk::Stderr(B64.decode(d).unwrap_or_default()))
                        .await;
                }
                ExecFrame::Exit(code) => return Ok(code),
                ExecFrame::Error(e) => return Err(VmmError::other(format!("guest exec: {e}"))),
            }
        }
    }
}

/// [`GuestExec`] through the guest init (no sshd or agent in the image).
pub struct VsockExec {
    pub agent: Agent,
}

#[async_trait]
impl GuestExec for VsockExec {
    async fn exec(&self, req: ExecRequest) -> Result<ExecOutput> {
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        // Too much output ends the call, which closes the guest's stream.
        let (exit_code, (stdout, stderr)) = tokio::try_join!(
            self.agent.exec(req, tx),
            collect_output(rx, MAX_COLLECTED_OUTPUT)
        )?;
        Ok(ExecOutput {
            exit_code,
            stdout,
            stderr,
        })
    }

    async fn exec_streaming(
        &self,
        req: ExecRequest,
        sink: tokio::sync::mpsc::Sender<ExecChunk>,
    ) -> Result<i64> {
        self.agent.exec(req, sink).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    /// A guest init that wants its key: the agent starts every TCP connection with
    /// `AUTH <key>` and an init given another key answers nothing.
    #[tokio::test]
    async fn the_tcp_link_starts_with_the_key() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            loop {
                let (s, _) = l.accept().await.unwrap();
                let mut r = BufReader::new(s);
                let mut auth = String::new();
                r.read_line(&mut auth).await.unwrap();
                if auth.trim() != "AUTH secret" {
                    continue;
                }
                let mut req = String::new();
                r.read_line(&mut req).await.unwrap();
                let reply = serde_json::to_string(&Reply::ok()).unwrap();
                r.get_mut()
                    .write_all(
                        format!(
                            "{reply}
"
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });
        let good = Agent::tcp(addr.clone(), "secret");
        good.request(&Request::Ping, Duration::from_secs(5))
            .await
            .unwrap();
        let bad = Agent::tcp(addr, "wrong");
        assert!(
            bad.request(&Request::Ping, Duration::from_secs(2))
                .await
                .is_err()
        );
    }

    /// A guest that answers every exec with `line` again and again, `times`
    /// times (`None`: without end), then exits 0.
    async fn hostile(line: Vec<u8>, times: Option<usize>) -> Agent {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            loop {
                let (s, _) = l.accept().await.unwrap();
                let line = line.clone();
                tokio::spawn(async move {
                    let mut r = BufReader::new(s);
                    let mut got = String::new();
                    r.read_line(&mut got).await.unwrap();
                    r.read_line(&mut got).await.unwrap();
                    let mut sent = 0;
                    while times.is_none_or(|t| sent < t) {
                        if r.get_mut().write_all(&line).await.is_err() {
                            return;
                        }
                        sent += 1;
                    }
                    let exit = serde_json::to_string(&ExecFrame::Exit(0)).unwrap();
                    let _ = r.get_mut().write_all(format!("{exit}\n").as_bytes()).await;
                });
            }
        });
        Agent::tcp(addr, "k")
    }

    /// A guest that takes a command and never ends it, silent or not, does
    /// not hold the host past the command's timeout.
    #[tokio::test]
    async fn a_guest_that_ignores_the_timeout_is_given_up_on() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let silent = Agent::tcp(l.local_addr().unwrap().to_string(), "k");
        let _open = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((s, _)) = l.accept().await {
                held.push(s);
            }
        });
        let endless = hostile(frame(16), None).await;
        let run = |agent: Agent| async move {
            let (tx, mut rx) = tokio::sync::mpsc::channel(4);
            tokio::spawn(async move { while rx.recv().await.is_some() {} });
            let req = ExecRequest::sh("true").timeout(Duration::from_millis(100));
            tokio::time::timeout(Duration::from_secs(20), agent.exec(req, tx))
                .await
                .expect("the host gives up by itself")
        };
        let (a, b) = tokio::join!(run(silent), run(endless));
        assert!(matches!(a, Err(VmmError::Timeout { .. })), "{a:?}");
        assert!(matches!(b, Err(VmmError::Timeout { .. })), "{b:?}");
    }

    fn frame(bytes: usize) -> Vec<u8> {
        let mut f = serde_json::to_vec(&ExecFrame::Stdout(B64.encode(vec![b'x'; bytes]))).unwrap();
        f.push(b'\n');
        f
    }

    #[tokio::test]
    async fn a_line_without_end_is_an_error_not_a_buffer() {
        let agent = hostile(vec![b'x'; 64 * 1024], None).await;
        let e = agent
            .request(&Request::Ping, Duration::from_secs(20))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("output too large"), "{e}");
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let e = agent.exec(ExecRequest::sh("true"), tx).await.unwrap_err();
        assert!(e.to_string().contains("output too large"), "{e}");
        // The longest line allowed, and one byte more.
        let mut line = Vec::new();
        let mut max = vec![b'y'; MAX_LINE];
        max.push(b'\n');
        assert!(read_line(&mut &max[..], &mut line).await.unwrap());
        assert_eq!(line.len(), MAX_LINE);
        max.insert(0, b'y');
        assert!(read_line(&mut &max[..], &mut line).await.is_err());
    }

    #[tokio::test]
    async fn collected_output_is_capped_and_streamed_output_is_not() {
        let chunk = 512 * 1024;
        let endless = VsockExec {
            agent: hostile(frame(chunk), None).await,
        };
        let e = tokio::time::timeout(
            Duration::from_secs(60),
            endless.exec(ExecRequest::sh("yes")),
        )
        .await
        .expect("ends at the limit")
        .unwrap_err();
        assert!(e.to_string().contains("output too large"), "{e}");

        // The same amount and more, streamed.
        let times = MAX_COLLECTED_OUTPUT / chunk + 8;
        let big = VsockExec {
            agent: hostile(frame(chunk), Some(times)).await,
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let count = async move {
            let mut n = 0;
            while let Some(ExecChunk::Stdout(b)) = rx.recv().await {
                n += b.len();
            }
            n
        };
        let (code, n) = tokio::join!(big.exec_streaming(ExecRequest::sh("yes"), tx), count);
        assert_eq!(code.unwrap(), 0);
        assert_eq!(n, times * chunk);
    }
}
