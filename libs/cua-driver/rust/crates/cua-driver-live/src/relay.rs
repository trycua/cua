// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Stdio clients of a daemon. Tool admission, the inventory and every session
//! identity stay in the daemon, and so does its host's policy. No path retries
//! a tool call that may have run.

use anyhow::{ensure, Context, Result};
use cua_driver_core::daemon::REPLY_DEADLINE;
use cua_driver_core::ipc::lanes::{self, Client, FrameReader, Message, Surface};
use cua_driver_core::protocol::{Request, Response};
use serde_json::{json, Value};
use std::io::{self, Write};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot};

use crate::{transport::to_stdio, Grant};

type Output = (Message, Option<Arc<FrameReader>>);

/// Keep encoding and a stalled stdout off the command path. A reader
/// reference stays with each queued descriptor across a reconnect.
fn stdout() -> Result<(mpsc::Sender<Output>, oneshot::Receiver<Result<()>>)> {
    let (tx, mut rx) = mpsc::channel::<Output>(16);
    let (done, drained) = oneshot::channel();
    std::thread::Builder::new()
        .name("cua-mcp-output".into())
        .spawn(move || {
            let mut drain = || -> Result<()> {
                let mut out = io::BufWriter::new(io::stdout().lock());
                let mut bytes = Vec::new();
                while let Some((message, frames)) = rx.blocking_recv() {
                    if let Some(value) = to_stdio(message, frames.as_deref(), &mut bytes)? {
                        serde_json::to_writer(&mut out, &value)?;
                        out.write_all(b"\n")?;
                        out.flush()?;
                    }
                }
                Ok(())
            };
            let _ = done.send(drain());
        })?;
    Ok((tx, drained))
}

async fn initialize(client: &mut Client) -> Result<()> {
    lanes::send(
        &mut client.writer,
        &json!({"jsonrpc":"2.0","id":0,"method":"initialize"}),
    )
    .await?;
    let response = client
        .reader
        .receive()
        .await?
        .context("daemon closed on initialize")?;
    ensure!(
        matches!(response.message, Message::Reply(v) if v["id"] == 0 && v.get("result").is_some()),
        "daemon refused initialize"
    );
    Ok(())
}

/// Run one of the three tools in the named session and return the same
/// `CallTool.Result` an MCP client gets.
pub fn call_tool(
    path: &str,
    session: &str,
    grant: Grant,
    name: &str,
    args: &Value,
) -> Result<Value> {
    let surface = Surface::Session {
        name: session.to_owned(),
        grant,
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut client = Client::connect(path, surface).await?;
            tokio::time::timeout(REPLY_DEADLINE, async {
                initialize(&mut client).await?;
                lanes::send(
                    &mut client.writer,
                    &json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                        "params":{"name":name,"arguments":args}}),
                )
                .await?;
                loop {
                    let record = client
                        .reader
                        .receive()
                        .await?
                        .context("daemon closed during call")?;
                    let reply = to_stdio(record.message, client.frames.as_ref(), &mut Vec::new())?;
                    let Some(mut reply) = reply.filter(|reply| reply["id"] == 1) else {
                        continue;
                    };
                    if let Some(error) = reply.get("error") {
                        anyhow::bail!(
                            "{}",
                            error["message"]
                                .as_str()
                                .unwrap_or("daemon rejected the call")
                        );
                    }
                    return Ok(reply["result"].take());
                }
            })
            .await
            .context("timed out waiting for the daemon, the action may have run")?
        })
}

/// Connect to a daemon whose SDK contract matches this build. A daemon can
/// outlive the package that started it.
async fn connect(path: &str, surface: Surface) -> Result<Client> {
    cua_driver_sdk::CuaDriver::connect(Some(path.to_owned()))?
        .metadata()
        .await?;
    Client::connect(path, surface).await
}

/// Serve MCP stdio through the daemon on `path` until either side closes. A
/// session ends with its daemon: nothing is replayed on another one.
pub async fn proxy(path: &str, grant: Grant) -> Result<()> {
    let client = connect(path, Surface::Live(grant)).await?;
    let (output, drained) = stdout()?;
    // The runtime shuts down in the background when a session closes with
    // stdin still open. Partial lines survive a push winning select.
    let mut input = lanes::Lines::new(
        tokio::io::BufReader::new(tokio::io::stdin()),
        lanes::MAX_COMMAND,
    );
    let Client {
        frames,
        mut reader,
        mut writer,
        ..
    } = client;
    let frames = frames.map(Arc::new);
    let mut pending = Vec::<Value>::new();
    let error = |reply: Response| -> Result<()> {
        output
            .try_send((Message::Reply(serde_json::to_value(reply)?), None))
            .context("MCP output stalled")
    };
    loop {
        let line = tokio::select! {
            biased;
            _ = output.closed() => break,
            event = reader.receive() => {
                let Ok(Some(record)) = event else {
                    for id in pending.drain(..) {
                        error(Response::error(id, -32603, "Daemon disconnected. Earlier actions may have run. Do not replay."))?;
                    }
                    break;
                };
                match &record.message {
                    Message::Reply(value) => pending.retain(|id| id != &value["id"]),
                    Message::Frame { .. } if output.capacity() < 4 => continue,
                    _ => {}
                }
                output.try_send((record.message, frames.clone())).context("MCP output stalled")?;
                continue;
            }
            line = input.next_input() => line?,
        };
        let line = match line {
            Some(lanes::Input::Line(line)) => line,
            Some(lanes::Input::TooLong) => {
                error(lanes::too_long())?;
                continue;
            }
            None => break,
        };
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Ok(req) = serde_json::from_slice::<Request>(&line) else {
            error(Response::parse_error())?;
            continue;
        };
        if let Some(id) = &req.id {
            // Invalid envelopes get an uncorrelated null-id error. Never
            // put such an id in the table of calls in flight.
            if let Err(reply) = cua_driver_core::mcp_wire::validate_request_envelope(&req) {
                error(reply)?;
                continue;
            }
            // The native watch isn't an MCP capability. Keep the existing
            // resource subscription and its feature gate at this edge.
            if matches!(req.method.as_str(), "desktop/watch" | "desktop/unwatch") {
                error(Response::method_not_found(id.clone(), &req.method))?;
                continue;
            }
            if pending.contains(id) {
                error(Response::error(
                    Value::Null,
                    -32600,
                    "duplicate in-flight request id",
                ))?;
                continue;
            }
            ensure!(pending.len() < 32, "too many outstanding MCP requests");
            pending.push(id.clone());
        } else if req.method == "notifications/cancelled" {
            if let Some(id) = req.params.as_ref().and_then(|p| p.get("requestId")) {
                pending.retain(|pending| pending != id);
            }
        } else {
            continue;
        }
        writer.write_all(&line).await?;
    }
    drop((reader, writer, output));
    tokio::time::timeout(std::time::Duration::from_secs(2), drained).await??
}
