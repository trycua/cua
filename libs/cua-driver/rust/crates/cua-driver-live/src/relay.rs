// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Stdio clients of a daemon. Tool admission, the inventory and every session
//! identity stay in the daemon. The only local decision is an independent,
//! possibly stricter policy of the process that owns stdin. No path retries a
//! tool call that may have run.

use anyhow::{ensure, Context, Result};
use cua_driver_core::daemon::{DaemonResponse, REPLY_DEADLINE};
use cua_driver_core::ipc::lanes::{self, Client, FrameReader, Message, Surface};
use cua_driver_core::policy;
use cua_driver_core::protocol::{Request, Response};
use serde_json::{json, Value};
use std::io::{self, Write};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot};

use crate::transport::to_stdio;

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

/// Run one tool call for `cua-driver call`, with the CLI's exit codes.
pub fn cli_call(path: &str, name: &str, args: &Value) -> Result<DaemonResponse> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut client = Client::connect(path, Surface::Cli).await?;
            tokio::time::timeout(REPLY_DEADLINE, async {
                initialize(&mut client).await?;
                lanes::send(
                    &mut client.writer,
                    &json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                "params":{"name":name,"arguments":args}}),
                )
                .await?;
                let record = client
                    .reader
                    .receive()
                    .await?
                    .context("daemon closed during call")?;
                let mut reply = to_stdio(record.message, client.frames.as_ref(), &mut Vec::new())?
                    .context("missing CLI receipt")?;
                ensure!(reply["id"] == 1, "unexpected CLI receipt");
                if let Some(error) = reply.get("error") {
                    let code = error["code"]
                        .as_i64()
                        .filter(|c| (1..=255).contains(c))
                        .unwrap_or(1) as i32;
                    Ok(DaemonResponse::err(
                        error["message"].as_str().unwrap_or("daemon rejected call"),
                        code,
                    ))
                } else {
                    Ok(DaemonResponse::ok(reply["result"].take()))
                }
            })
            .await
            .context("timed out waiting for daemon response, the command may have run")?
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

fn local_refusal(req: &Request) -> Option<Response> {
    if req.method != "tools/call" {
        return None;
    }
    let mut call = req.tool_call().ok()?;
    cua_driver_contract::window_id::normalize_window_id_args(&mut call.args);
    let error = policy::authorize_tool_call(&call.name, &call.args).err()?;
    let result = cua_driver_core::mcp_result::tool_error_result(
        error.to_string(),
        json!({"code":"permission_denied"}),
    );
    let reply = Response::ok(
        req.id.clone()?,
        cua_driver_core::mcp_result::conforming_tool_result(&call.name, result),
    );
    Some(match cua_driver_core::mcp_wire::classify_request(req) {
        Ok(era) => cua_driver_core::mcp_wire::finish_response(era, &req.method, reply),
        Err(error) => error,
    })
}

/// A partial write is just as ambiguous as losing a reply. Include the
/// current request in the failures and tell the caller to retire the link.
async fn forward_command(
    writer: &mut (impl tokio::io::AsyncWrite + Unpin),
    line: &[u8],
    pending: &mut Vec<(Value, bool)>,
    output: &mpsc::Sender<Output>,
) -> Result<bool> {
    if writer.write_all(line).await.is_ok() {
        return Ok(true);
    }
    fail_pending("write_error", pending, output).await?;
    Ok(false)
}

async fn fail_pending(
    reason: &'static str,
    pending: &mut Vec<(Value, bool)>,
    output: &mpsc::Sender<Output>,
) -> Result<()> {
    tracing::warn!(reason, pending = pending.len(), "MCP daemon disconnected");
    // There can be more outstanding commands than slots in the output
    // queue. Allow the stdout worker to drain, with one deadline per loss.
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        for (id, _) in pending.drain(..) {
            let reply = Response::error(
                id,
                -32603,
                "Daemon disconnected. Earlier actions may have run. Do not replay.",
            );
            output
                .send((Message::Reply(serde_json::to_value(reply)?), None))
                .await
                .context("MCP output closed")?;
        }
        anyhow::Ok(())
    })
    .await
    .context("MCP output stalled")?
}

/// Serve MCP stdio through the daemon on `path` until stdin closes. The
/// registry surface comes back after a daemon restart: `ensure_daemon` blocks
/// until one listens again. A live session ends with its daemon.
pub async fn proxy(
    path: &str,
    surface: Surface,
    ensure_daemon: impl Fn() -> Result<()> + Clone + Send + 'static,
) -> Result<()> {
    policy::validate_configured_policy()?;
    let mut client = connect(path, surface).await?;
    let tools = matches!(surface, Surface::Tools { .. });
    let policy = tools
        && (policy::configured_policy()
            .map_err(anyhow::Error::msg)?
            .is_some()
            || policy::configured_managed_policy()
                .map_err(anyhow::Error::msg)?
                .is_some());
    let (output, drained) = stdout()?;
    // run_mcp_runtime shuts down in the background when a live session
    // closes with stdin still open. Partial lines survive a push winning select.
    let mut input = lanes::Lines::new(
        tokio::io::BufReader::new(tokio::io::stdin()),
        lanes::MAX_COMMAND,
    );
    let mut frames = client.frames.take().map(Arc::new);
    let mut client = Some(client);
    let mut pending = Vec::<(Value, bool)>::new();
    let mut initialized = false;
    let mut eof = false;
    let error = |reply: Response| -> Result<()> {
        output
            .try_send((Message::Reply(serde_json::to_value(reply)?), None))
            .context("MCP output stalled")
    };
    loop {
        if eof && (!tools || pending.is_empty()) {
            break;
        }
        let line = tokio::select! {
            biased;
            _ = output.closed() => {
                tracing::warn!(pending = pending.len(), "MCP output closed");
                break;
            }
            event = async { client.as_mut().unwrap().reader.receive().await }, if client.is_some() => {
                match event {
                    Ok(Some(record)) => {
                        match &record.message {
                            Message::Reply(value) => {
                                if let Some(i) = pending.iter().position(|(id,_)| id == &value["id"]) {
                                    let (_, init) = pending.remove(i);
                                    initialized |= init && value.get("result").is_some();
                                }
                            }
                            Message::Frame { .. } if output.capacity() < 4 => continue,
                            _ => {}
                        }
                        output.try_send((record.message, frames.clone())).context("MCP output stalled")?;
                    }
                    loss => {
                        let reason = if loss.is_err() { "read_error" } else { "eof" };
                        client = None;
                        frames = None;
                        fail_pending(reason, &mut pending, &output).await?;
                        if !tools { break; }
                    }
                }
                continue;
            }
            line = input.next_input(), if !eof => line?,
        };
        let line = match line {
            Some(lanes::Input::Line(line)) => line,
            Some(lanes::Input::TooLong) => {
                error(lanes::too_long())?;
                continue;
            }
            None => {
                tracing::info!(pending = pending.len(), "MCP stdin closed");
                eof = true;
                continue;
            }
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
            // put such an id in the table that drains on stdin EOF.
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
            if pending.iter().any(|(pending, _)| pending == id) {
                error(Response::error(
                    Value::Null,
                    -32600,
                    "duplicate in-flight request id",
                ))?;
                continue;
            }
            if policy {
                if let Some(denial) = local_refusal(&req) {
                    error(denial)?;
                    continue;
                }
            }
            if client.is_none() {
                let reconnect = async {
                    tokio::task::spawn_blocking(ensure_daemon.clone()).await??;
                    let mut client = connect(path, surface).await?;
                    if initialized {
                        // Restore only a successful legacy negotiation. Never
                        // resend an action or a modern client's capabilities.
                        initialize(&mut client).await?;
                    }
                    anyhow::Ok(client)
                };
                match reconnect.await {
                    Ok(mut fresh) => {
                        frames = fresh.frames.take().map(Arc::new);
                        client = Some(fresh);
                        tracing::info!("MCP daemon reconnected");
                    }
                    Err(e) => {
                        tracing::warn!("MCP daemon reconnect failed");
                        error(Response::error(
                            id.clone(),
                            -32603,
                            format!("reconnecting to daemon: {e}"),
                        ))?;
                        continue;
                    }
                }
            }
            ensure!(pending.len() < 32, "too many outstanding MCP requests");
            pending.push((id.clone(), req.method == "initialize"));
        } else if req.method == "notifications/cancelled" {
            if let Some(id) = req.params.as_ref().and_then(|p| p.get("requestId")) {
                pending.retain(|(pending, _)| pending != id);
            }
        } else {
            continue;
        }
        let Some(c) = &mut client else { continue };
        if !forward_command(&mut c.writer, &line, &mut pending, &output).await? {
            client = None;
            frames = None;
            if !tools {
                break;
            }
        }
    }
    drop((client, output));
    tokio::time::timeout(std::time::Duration::from_secs(2), drained).await??
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn partial_write_fails_all_pending_requests_even_with_one_output_slot() {
        let (output, mut replies) = mpsc::channel(1);
        let mut pending = vec![(json!(1), false), (json!("two"), false)];
        let (mut writer, mut peer) = tokio::io::duplex(1);
        let drain = tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            assert_eq!(peer.read_u8().await.unwrap(), b'{');
            drop(peer);
            for id in [json!(1), json!("two")] {
                let (Message::Reply(reply), None) = replies.recv().await.unwrap() else {
                    panic!("expected a disconnect reply");
                };
                assert_eq!(reply["id"], id);
                assert_eq!(reply["error"]["code"], -32603);
            }
            assert!(replies.recv().await.is_none());
        });
        let sent = forward_command(&mut writer, b"{}\n", &mut pending, &output)
            .await
            .unwrap();
        assert!(!sent);
        assert!(pending.is_empty());
        drop(output);
        drain.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn disconnect_does_not_wait_indefinitely_for_stalled_output() {
        let (output, _replies) = mpsc::channel(1);
        let mut pending = vec![(json!(1), false), (json!(2), false)];
        let error = fail_pending("eof", &mut pending, &output)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "MCP output stalled");
    }
}
