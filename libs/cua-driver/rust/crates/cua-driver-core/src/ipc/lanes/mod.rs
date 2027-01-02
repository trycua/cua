// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Local daemon protocol v1. A single ordered JSON stream carries commands,
//! correlated replies and desktop events. The only platform-specific step
//! is conveying the session's read-only frame mapping during session_begin.
//! No new endpoint, network credential or capture authority.

#[cfg(unix)]
#[path = "unix.rs"]
mod os;
#[cfg(windows)]
#[path = "windows.rs"]
mod os;
mod ring;

#[cfg(windows)]
pub use os::process_user_sid;
pub use ring::{Frame, FrameReader, FrameWriter, PixelFormat, TargetEpoch, CAPACITY, SLOTS};

use super::{ConnectPolicy, LocalIpcStream};
use crate::{
    daemon::DaemonResponse,
    image_defaults::ImageDefaults,
    mcp_wire::{validate_request_envelope, ProtocolEra, ProtocolSession},
    protocol::{Request, Response},
};
use anyhow::{bail, ensure, Context, Result};
use futures_util::FutureExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io;
use std::pin::Pin;
use std::task::{Context as TaskContext, Poll};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
    ReadBuf,
};

pub const VERSION: u32 = 1;
pub const MAX_COMMAND: usize = 1024 * 1024;
pub const MAX_REPLY: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Surface {
    /// A direct CLI call. No proxy approval or caller-provided transport id.
    Cli,
    Tools {
        text_only: bool,
    },
    Live(LiveGrant),
}

/// Host-selected live session options. An absent PID lets the packed tools
/// choose the process. Omit new options on the wire for older daemons.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LiveGrant {
    pub pid: Option<u32>,
    /// Foreground input, pointer movement and potentially overlapping crops.
    pub foreground: bool,
    /// Permit window activation independently of foreground input.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub allow_foreground: bool,
    #[serde(skip_serializing_if = "ImageDefaults::is_empty")]
    pub image: ImageDefaults,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hello {
    pub version: u32,
    pub surface: Surface,
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct WindowSessionId(pub String);

/// Fields are scoped to this connection's selected target. Events cannot
/// be submitted as input, extend a watch, or select a different target.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Message {
    Reply(Value),
    Notice(Value),
    Focus {
        epoch: TargetEpoch,
        window: Option<u64>,
    },
    Windows {
        epoch: TargetEpoch,
        modals: Vec<u64>,
        popups: Vec<u64>,
    },
    Interrupted {
        epoch: TargetEpoch,
        reason: String,
    },
    Frame {
        #[serde(flatten)]
        frame: Frame,
        #[serde(rename = "w_id")]
        window: u64,
        #[serde(rename = "p")]
        sample: u64,
    },
}

/// Sequence numbers cover both receipts and events, in emission order.
/// A single writer assigns them after coalescing display-only frames.
#[derive(Debug, Serialize, Deserialize)]
pub struct Record {
    #[serde(rename = "q")]
    pub seq: u64,
    #[serde(flatten)]
    pub message: Message,
}

#[derive(Default)]
pub struct Sequence(u64);

impl Sequence {
    pub fn encode(&mut self, message: Message) -> Result<Vec<u8>> {
        let seq = self
            .0
            .checked_add(1)
            .context("control sequence exhausted")?;
        let bytes = line(&Record { seq, message }, MAX_REPLY)?;
        self.0 = seq;
        Ok(bytes)
    }

    pub fn decode(&mut self, bytes: &[u8]) -> Result<Record> {
        let record: Record = serde_json::from_slice(bytes)?;
        ensure!(
            self.0.checked_add(1) == Some(record.seq),
            "out-of-order daemon record"
        );
        self.0 = record.seq;
        Ok(record)
    }
}

pub fn line(value: &impl Serialize, limit: usize) -> Result<Vec<u8>> {
    let mut buf = serde_json::to_vec(value)?;
    ensure!(buf.len() < limit, "control line too long");
    buf.push(b'\n');
    Ok(buf)
}

const MAX_HEADERS: usize = 32;

// Arbitrary non-JSON lines (including URLs) belong to the JSON-RPC parser.
fn starts_headers(line: &[u8]) -> bool {
    let starts = |prefix: &[u8]| {
        line.get(..prefix.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
    };
    matches!(line.first(), Some(b'C' | b'c'))
        && (starts(b"Content-Length:") || starts(b"Content-Type:"))
}

/// Bounded and cancellation-safe, including when a select branch wins
/// between two partial reads. Daemon commands require a trailing newline.
pub struct Lines<R> {
    reader: R,
    partial: Vec<u8>,
    limit: usize,
    /// The next bytes still belong to a line already reported as too long.
    skipping: bool,
    stdio: bool,
    header_count: usize,
    /// A length becomes active once the blank separator resets header_count.
    content_length: Option<usize>,
    skip_bytes: usize,
}

/// One client message, with any stdio framing headers removed.
#[derive(Debug, PartialEq)]
pub enum Input {
    Line(Vec<u8>),
    /// The line reached the limit. None of it is kept.
    TooLong,
}

/// The reply to [`Input::TooLong`]. The id is in the line nobody kept.
pub fn too_long() -> Response {
    Response::error(
        Value::Null,
        -32600,
        format!("Request exceeds {MAX_COMMAND} bytes. Nothing was run. Send it in smaller parts."),
    )
}

impl<R: AsyncBufRead + Unpin> Lines<R> {
    pub fn new(reader: R, limit: usize) -> Self {
        Self {
            reader,
            partial: Vec::new(),
            limit,
            skipping: false,
            stdio: false,
            header_count: 0,
            content_length: None,
            skip_bytes: 0,
        }
    }

    /// MCP stdio also accepts Content-Length framing and a final line at EOF,
    /// and ignores blank messages.
    pub fn new_stdio(reader: R, limit: usize) -> Self {
        Self {
            stdio: true,
            ..Self::new(reader, limit)
        }
    }

    pub fn into_inner(self) -> R {
        self.reader
    }

    /// The next line from a peer that keeps to the limit.
    pub async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        Ok(match self.next_input().await? {
            Some(Input::Line(line)) => Some(line),
            Some(Input::TooLong) => bail!("oversized control line"),
            None => None,
        })
    }

    fn parse_header_line(&mut self) -> Result<()> {
        ensure!(self.header_count < MAX_HEADERS, "too many framing headers");
        self.header_count += 1;
        let line = std::str::from_utf8(&self.partial[..self.partial.len() - 1])?;
        let (name, value) = line
            .strip_suffix('\r')
            .unwrap_or(line)
            .split_once(':')
            .context("malformed framing header")?;
        ensure!(
            !name.is_empty()
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !value.bytes().any(|b| b.is_ascii_control() && b != b'\t'),
            "malformed framing header"
        );
        if name.eq_ignore_ascii_case("Content-Length") {
            ensure!(
                self.content_length.is_none(),
                "duplicate Content-Length header"
            );
            let value = value.trim_ascii();
            ensure!(
                value.bytes().all(|b| b.is_ascii_digit()),
                "invalid Content-Length header"
            );
            self.content_length = Some(value.parse().context("invalid Content-Length header")?);
        }
        Ok(())
    }

    /// Report an oversized message once, then resume at the next boundary.
    pub async fn next_input(&mut self) -> Result<Option<Input>> {
        loop {
            while self.skip_bytes > 0 {
                let chunk = self.reader.fill_buf().await?;
                if chunk.is_empty() {
                    return Ok(None);
                }
                let take = chunk.len().min(self.skip_bytes);
                self.reader.consume(take);
                self.skip_bytes -= take;
            }
            if let Some(len) = self.content_length.filter(|_| self.header_count == 0) {
                // Leave room for the newline on the daemon socket.
                if len >= self.limit {
                    self.content_length = None;
                    self.skip_bytes = len;
                    return Ok(Some(Input::TooLong));
                }
                while self.partial.len() < len {
                    let chunk = self.reader.fill_buf().await?;
                    ensure!(!chunk.is_empty(), "truncated Content-Length payload");
                    let take = chunk.len().min(len - self.partial.len());
                    self.partial.extend_from_slice(&chunk[..take]);
                    self.reader.consume(take);
                }
                self.content_length = None;
                let body = std::mem::take(&mut self.partial);
                if body.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                return Ok(Some(Input::Line(body)));
            }

            let room = self.limit - self.partial.len();
            (&mut self.reader)
                .take(room as u64)
                .read_until(b'\n', &mut self.partial)
                .await?;
            let ended = self.partial.last() == Some(&b'\n');
            if self.stdio
                && !self.skipping
                && (self.header_count > 0 || starts_headers(&self.partial))
            {
                ensure!(ended, "truncated or oversized Content-Length header block");
                if self.partial.iter().all(u8::is_ascii_whitespace) {
                    self.content_length
                        .context("missing Content-Length header")?;
                    self.header_count = 0;
                } else {
                    self.parse_header_line()?;
                }
                self.partial.clear();
                continue;
            }
            let too_long = !ended && self.partial.len() == self.limit;
            if !ended && !too_long {
                ensure!(
                    self.stdio || self.partial.is_empty(),
                    "truncated control line"
                );
                if self.partial.is_empty() || self.skipping {
                    return Ok(None);
                }
            }
            let line = std::mem::take(&mut self.partial);
            if std::mem::replace(&mut self.skipping, too_long) {
                continue;
            }
            if too_long {
                return Ok(Some(Input::TooLong));
            }
            if self.stdio && line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            return Ok(Some(Input::Line(line)));
        }
    }
}

/// Use the same stdio decoder on a dedicated blocking input thread. Unlike
/// Tokio stdin, this thread does not hold up runtime shutdown on an open pipe.
pub struct SyncLines<R>(Lines<SyncBufRead<R>>);

impl<R: io::BufRead + Unpin> SyncLines<R> {
    pub fn new_stdio(reader: R, limit: usize) -> Self {
        Self(Lines::new_stdio(SyncBufRead(reader), limit))
    }

    pub fn next_input(&mut self) -> Result<Option<Input>> {
        self.0
            .next_input()
            .now_or_never()
            .expect("blocking reader is always ready")
    }
}

struct SyncBufRead<R>(R);

impl<R: io::Read + Unpin> AsyncRead for SyncBufRead<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let n = self.get_mut().0.read(buf.initialize_unfilled())?;
        buf.advance(n);
        Poll::Ready(Ok(()))
    }
}

impl<R: io::BufRead + Unpin> AsyncBufRead for SyncBufRead<R> {
    fn poll_fill_buf(self: Pin<&mut Self>, _: &mut TaskContext<'_>) -> Poll<io::Result<&[u8]>> {
        Poll::Ready(self.get_mut().0.fill_buf())
    }

    fn consume(self: Pin<&mut Self>, amt: usize) {
        self.get_mut().0.consume(amt);
    }
}

/// One mutating operation owns the actor. Other IDs may use metadata and
/// pings while it runs. No backlog of admitted mutations can hide Stop.
/// The caller drops the interrupted future before sending its receipt.
#[derive(Default)]
pub struct Commands(ProtocolSession);

pub struct Admitted {
    pub request: Request,
    pub id: Value,
    pub era: ProtocolEra,
}

pub enum Dispatch {
    Ignore,
    Cancel,
    Stop(Admitted),
    Request(Admitted),
}

impl Commands {
    pub fn admit(&mut self, req: Request, active: Option<&Value>) -> Result<Dispatch, Response> {
        let Some(id) = &req.id else {
            return Ok(
                if req.jsonrpc == "2.0"
                    && req.method == "notifications/cancelled"
                    && active.is_some()
                    && req.params.as_ref().and_then(|p| p.get("requestId")) == active
                {
                    Dispatch::Cancel
                } else {
                    Dispatch::Ignore
                },
            );
        };
        // Invalid and duplicate requests must not mutate the negotiation
        // state, cancel a turn or make an uncorrelatable receipt.
        validate_request_envelope(&req)?;
        if active == Some(id) {
            return Err(Response::error(
                Value::Null,
                -32600,
                "duplicate in-flight request id",
            ));
        }
        let era = self.0.validate(&req)?;
        let stop = req.method == "stop"
            || (req.method == "tools/call"
                && req.params.as_ref().is_some_and(|p| {
                    p["name"] == "computer" && p["arguments"] == json!({"stop":true})
                }));
        let admitted = Admitted {
            id: id.clone(),
            request: req,
            era,
        };
        Ok(if stop {
            Dispatch::Stop(admitted)
        } else {
            Dispatch::Request(admitted)
        })
    }
}

#[cfg(unix)]
pub type ServerWriter = tokio::net::unix::OwnedWriteHalf;
#[cfg(windows)]
pub type ServerWriter = tokio::io::WriteHalf<tokio::net::windows::named_pipe::NamedPipeServer>;

/// Call only after OS peer authentication and grant validation. The
/// transport identity is minted by the daemon, never by a command.
pub async fn acknowledge(
    writer: &mut ServerWriter,
    session: &WindowSessionId,
    frames: &FrameWriter,
) -> Result<()> {
    #[cfg(unix)]
    let mapping = "scm_rights";
    #[cfg(windows)]
    let mapping = frames.handle.wire_id().to_string();
    let mut fields = json!({
        "session_begin":true, "version":VERSION, "session":session, "mapping":mapping
    });
    let documents = crate::restrictions::exclusion_documents().map_err(anyhow::Error::msg)?;
    if !documents.is_empty() {
        fields["exclusion_documents"] = json!(documents);
    }
    let ack = line(&DaemonResponse::ok(fields), MAX_COMMAND)?;
    #[cfg(unix)]
    os::send(writer.as_ref(), &frames.handle, &ack).await?;
    #[cfg(windows)]
    writer.write_all(&ack).await?;
    writer.flush().await?;
    Ok(())
}

/// A native consumer can drive commands and read pushes independently.
/// A compatibility byte relay may strip ancillary data. Control still
/// works, but such a client cannot read an image.
pub struct Client {
    pub session: WindowSessionId,
    pub frames: Option<FrameReader>,
    pub writer: tokio::io::WriteHalf<LocalIpcStream>,
    pub reader: Receiver<BufReader<tokio::io::ReadHalf<LocalIpcStream>>>,
}

pub struct Receiver<R> {
    lines: Lines<R>,
    sequence: Sequence,
}

impl<R: AsyncBufRead + Unpin> Receiver<R> {
    pub fn new(reader: R) -> Self {
        Self {
            lines: Lines::new(reader, MAX_REPLY),
            sequence: Sequence::default(),
        }
    }

    pub async fn receive(&mut self) -> Result<Option<Record>> {
        self.lines
            .next()
            .await?
            .map(|bytes| self.sequence.decode(&bytes))
            .transpose()
    }
}

// A local CLI or MCP proxy cannot inspect native recipients. Refuse an
// older or differently configured daemon before forwarding a single tool.
fn require_exclusions(required: &[String], acknowledgement: &Value) -> Result<()> {
    let enforced = acknowledgement["exclusion_documents"].as_array();
    ensure!(required.iter().all(|id| enforced.is_some_and(|ids|
        ids.iter().any(|item| item.as_str() == Some(id.as_str()))
    )), "The daemon does not enforce the configured application exclusions. Start it with the same policy file.");
    Ok(())
}

impl Client {
    /// Refuses a daemon from before this protocol instead of downgrading.
    pub async fn connect(path: &str, surface: Surface) -> Result<Self> {
        let stream = LocalIpcStream::connect(path, ConnectPolicy::STARTUP).await?;
        tokio::time::timeout(
            std::time::Duration::from_secs(4),
            Self::open(stream, surface),
        )
        .await
        .context("daemon session acknowledgement timed out")?
    }

    async fn open(mut stream: LocalIpcStream, surface: Surface) -> Result<Self> {
        // Ask for the pipe server's kernel session before splitting the stream.
        #[cfg(windows)]
        let server_session =
            os::pipe_server_session_id(&stream.0).context("could not resolve daemon session id")?;
        let begin = json!({"method":"session_begin","args":Hello{version:VERSION, surface}});
        send(&mut stream, &begin).await?;
        #[cfg(unix)]
        let (first, handle) = os::receive(&stream.0).await?;
        let (reader, writer) = tokio::io::split(stream);
        let mut reader = Receiver::new(BufReader::new(reader));
        #[cfg(unix)]
        reader.lines.partial.push(first);
        let ack = reader
            .lines
            .next()
            .await?
            .context("daemon closed during session setup")?;
        let ack: DaemonResponse = serde_json::from_slice(&ack)?;
        if !ack.ok {
            bail!(
                "{}",
                ack.error.as_deref().unwrap_or("daemon rejected session")
            );
        }
        let result = ack.result.context("missing session acknowledgement")?;
        ensure!(
            result["session_begin"] == true,
            "invalid session acknowledgement"
        );
        ensure!(
            result["version"] == VERSION,
            "the running daemon speaks another protocol version. Stop it with `cua-driver stop` and retry"
        );
        let required = crate::restrictions::exclusion_documents().map_err(anyhow::Error::msg)?;
        require_exclusions(&required, &result)?;
        let session: WindowSessionId = serde_json::from_value(result["session"].clone())?;
        ensure!(!session.0.is_empty(), "missing session id");
        #[cfg(unix)]
        ensure!(result["mapping"] == "scm_rights", "invalid frame handoff");
        #[cfg(windows)]
        let handle = {
            let id = uuid::Uuid::parse_str(
                result["mapping"]
                    .as_str()
                    .context("missing frame mapping")?,
            )?;
            Some(os::ReadHandle::for_session(id, server_session))
        };
        let frames = handle.as_ref().map(FrameReader::open).transpose()?;
        Ok(Self {
            session,
            frames,
            reader,
            writer,
        })
    }
}

pub async fn send(writer: &mut (impl AsyncWrite + Unpin), command: &impl Serialize) -> Result<()> {
    writer.write_all(&line(command, MAX_COMMAND)?).await?;
    writer.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests;
