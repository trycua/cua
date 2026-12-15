// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Stdio host for the experimental tool. A cancellation or disconnect ends
//! the session. There is never a backlog of accepted action programs.

use super::{program, text, Live};
use anyhow::Result;
use cua_driver_core::{
    mcp_wire::{self, ProtocolSession},
    protocol::{initialize_result, Request, Response},
};
use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use tokio::sync::mpsc;

fn send(reply: Response) -> Result<()> {
    let mut out = std::io::stdout().lock();
    serde_json::to_writer(&mut out, &reply)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

async fn execute(live: &mut Live, req: &Request, id: Value) -> Response {
    let Ok(call) = req.tool_call() else {
        return Response::error(id, -32602, "missing tool");
    };
    if call.name != "computer" {
        return Response::error(id, -32602, "unknown tool");
    }
    let turn = match serde_json::from_value(call.args) {
        Ok(t) => t,
        Err(e) => {
            return Response::error(id, -32602, format!("Invalid program, nothing sent: {e}"))
        }
    };
    match live.turn(turn).await {
        Ok(result) => Response::ok(id, result),
        Err(err) => {
            live.view = None;
            live.stop_camera().await;
            Response::ok(
                id,
                json!({"content":[text(format!("{err}. Observe again before deciding whether to retry. Earlier input may have been sent."))],"isError":true}),
            )
        }
    }
}

fn stop_request(req: &Request) -> bool {
    req.method == "tools/call"
        && req
            .tool_call()
            .is_ok_and(|c| c.name == "computer" && c.args == json!({"stop":true}))
}

pub async fn serve(live: &mut Live) -> Result<()> {
    let (tx, mut rx) = mpsc::channel(1);
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        loop {
            let mut line = String::new();
            if !matches!(
                input.by_ref().take(65537).read_line(&mut line),
                Ok(1..=65536)
            ) {
                break;
            }
            if tx
                .blocking_send(serde_json::from_str::<Request>(&line))
                .is_err()
            {
                break;
            }
        }
    });
    let mut protocol = ProtocolSession::default();
    while let Some(message) = rx.recv().await {
        let Ok(req) = message else {
            send(Response::parse_error())?;
            continue;
        };
        let Some(id) = req.id.clone() else { continue };
        let era = match protocol.validate(&req) {
            Ok(e) => e,
            Err(reply) => {
                send(reply)?;
                continue;
            }
        };
        let reply = match req.method.as_str() {
            "initialize" => {
                let mut info = initialize_result();
                info["capabilities"] = json!({"tools":{}});
                info["instructions"] = json!(
                    "Use computer({}) to see the authorized app. Batch known actions and stop at decisions. Views are single-use."
                );
                Response::ok(id, info)
            }
            "ping" => Response::ok(id, json!({})),
            "tools/list" => Response::ok(id, program::inventory()),
            "tools/call" => {
                let running = execute(live, &req, id.clone());
                tokio::pin!(running);
                loop {
                    tokio::select! {
                        biased;
                        message = rx.recv() => match message {
                            None => return Ok(()),
                            Some(Ok(other)) if other.method == "notifications/cancelled" &&
                                other.params.as_ref().and_then(|p| p.get("requestId")) == Some(&id) => return Ok(()),
                            Some(Ok(other)) if stop_request(&other) => {
                                send(Response::error(id, -32800, "Stopped. Earlier actions may have run."))?;
                                if let Some(stop_id) = other.id {
                                    send(Response::ok(stop_id, json!({"content":[text("Stopping live session.")]})))?;
                                }
                                return Ok(());
                            }
                            Some(Ok(other)) => if let Some(other_id) = other.id {
                                send(Response::error(other_id, -32000, "A turn is in progress. No actions queued."))?;
                            },
                            Some(Err(_)) => send(Response::parse_error())?,
                        },
                        result = &mut running => break result
                    }
                }
            }
            _ => Response::method_not_found(id, &req.method),
        };
        send(mcp_wire::finish_response(era, &req.method, reply))?;
    }
    Ok(())
}
