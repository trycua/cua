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
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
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

enum HeaderLine {
    ContentLength(usize),
    Other,
}

fn parse_header_line(line: &[u8], limit: usize) -> Result<Option<HeaderLine>> {
    let Ok(text) = std::str::from_utf8(line) else {
        return Ok(None);
    };
    let trimmed = text.trim_end_matches(['\r', '\n']);
    let Some((name, value)) = trimmed.split_once(':') else {
        return Ok(None);
    };
    let name = name.trim();
    if name.is_empty()
        || !name.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Ok(None);
    }
    if name.eq_ignore_ascii_case("content-length") {
        let value = value.trim();
        ensure!(
            !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()),
            "invalid Content-Length header"
        );
        let len: usize = value.parse().context("invalid Content-Length header")?;
        ensure!(len <= limit, "Content-Length {len} exceeds maximum {limit}");
        return Ok(Some(HeaderLine::ContentLength(len)));
    }
    Ok(Some(HeaderLine::Other))
}

/// Read one JSONL or `Content-Length:`-framed message synchronously from a
/// buffered reader, skipping blank/whitespace-only lines. Accepts a final
/// non-empty JSONL line at EOF without a trailing newline and reports lines
/// that hit `limit` without a newline as [`Input::TooLong`] after discarding
/// through the next newline.
pub fn read_sync_input(
    reader: &mut impl std::io::BufRead,
    limit: usize,
) -> Result<Option<Input>> {
    use std::io::{BufRead as _, Read as _};
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = reader
            .by_ref()
            .take(limit as u64)
            .read_until(b'\n', &mut buf)?;
        if n == 0 && buf.is_empty() {
            return Ok(None);
        }
        if buf.last() != Some(&b'\n') {
            if buf.len() >= limit {
                reader.skip_until(b'\n')?;
                return Ok(Some(Input::TooLong));
            }
            if buf.iter().all(u8::is_ascii_whitespace) {
                return Ok(None);
            }
            if parse_header_line(&buf, limit)?.is_some() {
                bail!("truncated Content-Length header block");
            }
            return Ok(Some(Input::Line(buf)));
        }
        if buf.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        if let Some(first_header) = parse_header_line(&buf, limit)? {
            let mut content_length = match first_header {
                HeaderLine::ContentLength(len) => Some(len),
                HeaderLine::Other => None,
            };
            let mut header_count = 1usize;
            loop {
                buf.clear();
                let hn = reader
                    .by_ref()
                    .take(limit as u64)
                    .read_until(b'\n', &mut buf)?;
                ensure!(
                    hn > 0 && buf.last() == Some(&b'\n'),
                    "truncated or oversized Content-Length header block"
                );
                if buf.iter().all(u8::is_ascii_whitespace) {
                    break;
                }
                header_count += 1;
                ensure!(
                    header_count <= MAX_HEADERS,
                    "too many framing headers (max {MAX_HEADERS})"
                );
                let header = parse_header_line(&buf, limit)?
                    .ok_or_else(|| anyhow::anyhow!("malformed Content-Length header line"))?;
                if let HeaderLine::ContentLength(len) = header {
                    ensure!(content_length.is_none(), "duplicate Content-Length header");
                    content_length = Some(len);
                }
            }
            let body_len =
                content_length.ok_or_else(|| anyhow::anyhow!("missing Content-Length header"))?;
            let mut body = vec![0u8; body_len];
            reader
                .read_exact(&mut body)
                .context("truncated Content-Length payload")?;
            if body.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            return Ok(Some(Input::Line(body)));
        }
        return Ok(Some(Input::Line(buf)));
    }
}

/// Read one JSONL or `Content-Length:`-framed message synchronously from a
/// buffered reader, rejecting lines that exceed `limit`.
pub fn read_sync_frame(
    reader: &mut impl std::io::BufRead,
    limit: usize,
) -> Result<Option<Vec<u8>>> {
    Ok(match read_sync_input(reader, limit)? {
        Some(Input::Line(frame)) => Some(frame),
        Some(Input::TooLong) => bail!("oversized control line"),
        None => None,
    })
}

/// Bounded and cancellation-safe, including when a select branch wins
/// between two partial reads. A truncated command must never execute.
/// Supports both newline-delimited JSONL and `Content-Length:` stdio framing
/// while ignoring blank lines.
pub struct Lines<R> {
    reader: R,
    partial: Vec<u8>,
    content_length: Option<usize>,
    header_count: usize,
    in_headers: bool,
    allow_eof_line: bool,
    limit: usize,
    /// The next bytes still belong to a line already reported as too long.
    skipping: bool,
}

/// What a client sent on one line.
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
            content_length: None,
            header_count: 0,
            in_headers: false,
            allow_eof_line: false,
            limit,
            skipping: false,
        }
    }

    /// Stdio reader variant that also accepts a final non-empty JSONL line at
    /// EOF without a trailing newline (matching `BufRead::read_line`).
    pub fn new_stdio(reader: R, limit: usize) -> Self {
        Self {
            allow_eof_line: true,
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

    /// The next frame from a client that may exceed the limit. Supports both
    /// JSONL and `Content-Length:` headers while skipping oversized JSONL lines
    /// whole so the next message is read from its start.
    pub async fn next_input(&mut self) -> Result<Option<Input>> {
        loop {
            if self.skipping {
                let room = self.limit.saturating_sub(self.partial.len());
                (&mut self.reader)
                    .take(room as u64)
                    .read_until(b'\n', &mut self.partial)
                    .await?;
                let ended = self.partial.last() == Some(&b'\n');
                if !ended && self.partial.len() < self.limit {
                    self.skipping = false;
                    if self.allow_eof_line {
                        self.partial.clear();
                        return Ok(None);
                    }
                    ensure!(self.partial.is_empty(), "truncated control line");
                    return Ok(None);
                }
                self.partial.clear();
                self.skipping = !ended;
                continue;
            }

            if self.in_headers {
                let room = self.limit.saturating_sub(self.partial.len());
                let n = (&mut self.reader)
                    .take(room as u64)
                    .read_until(b'\n', &mut self.partial)
                    .await?;
                ensure!(
                    n > 0 && self.partial.last() == Some(&b'\n'),
                    "truncated or oversized Content-Length header block"
                );
                if self.partial.iter().all(u8::is_ascii_whitespace) {
                    self.partial.clear();
                    self.in_headers = false;
                    self.header_count = 0;
                    ensure!(
                        self.content_length.is_some(),
                        "missing Content-Length header"
                    );
                    continue;
                }
                self.header_count += 1;
                ensure!(
                    self.header_count <= MAX_HEADERS,
                    "too many framing headers (max {MAX_HEADERS})"
                );
                let header = parse_header_line(&self.partial, self.limit)?
                    .ok_or_else(|| anyhow::anyhow!("malformed Content-Length header line"))?;
                self.partial.clear();
                if let HeaderLine::ContentLength(len) = header {
                    ensure!(
                        self.content_length.is_none(),
                        "duplicate Content-Length header"
                    );
                    self.content_length = Some(len);
                }
                continue;
            }

            if let Some(body_len) = self.content_length {
                while self.partial.len() < body_len {
                    let rem = body_len - self.partial.len();
                    let chunk = self.reader.fill_buf().await?;
                    ensure!(!chunk.is_empty(), "truncated Content-Length payload");
                    let take = chunk.len().min(rem);
                    self.partial.extend_from_slice(&chunk[..take]);
                    self.reader.consume(take);
                }
                self.content_length = None;
                let payload = std::mem::take(&mut self.partial);
                if payload.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                return Ok(Some(Input::Line(payload)));
            }

            let room = self.limit.saturating_sub(self.partial.len());
            (&mut self.reader)
                .take(room as u64)
                .read_until(b'\n', &mut self.partial)
                .await?;
            let ended = self.partial.last() == Some(&b'\n');
            if !ended && self.partial.len() < self.limit {
                if self.partial.is_empty() {
                    return Ok(None);
                }
                if self.allow_eof_line {
                    let line = std::mem::take(&mut self.partial);
                    if line.iter().all(u8::is_ascii_whitespace) {
                        return Ok(None);
                    }
                    if parse_header_line(&line, self.limit)?.is_some() {
                        bail!("truncated Content-Length header block");
                    }
                    return Ok(Some(Input::Line(line)));
                }
                bail!("truncated control line");
            }
            if !ended {
                self.partial.clear();
                self.skipping = true;
                return Ok(Some(Input::TooLong));
            }
            if self.partial.iter().all(u8::is_ascii_whitespace) {
                self.partial.clear();
                continue;
            }
            if let Some(first_header) = parse_header_line(&self.partial, self.limit)? {
                self.partial.clear();
                self.in_headers = true;
                self.header_count = 1;
                self.content_length = match first_header {
                    HeaderLine::ContentLength(len) => Some(len),
                    HeaderLine::Other => None,
                };
                continue;
            }
            return Ok(Some(Input::Line(std::mem::take(&mut self.partial))));
        }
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
