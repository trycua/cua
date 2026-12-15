// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Stdio host for the experimental tool. A cancellation or disconnect ends
//! the session. There is never a backlog of accepted action programs.

use super::{preview::Viewer, program, text, Journal, Live};
use anyhow::Result;
use cua_driver_core::{
    mcp_wire::{self, ProtocolSession},
    protocol::{initialize_result, Request, Response},
};
use serde_json::{json, Value};
use std::io::{self, BufRead, Read};
use tokio::sync::mpsc;

mod output;
use output::Output;

fn parse_turn(req: &Request) -> Result<program::Turn, String> {
    let call = req.tool_call().map_err(|_| "missing tool")?;
    if call.name != "computer" {
        return Err("unknown tool".into());
    }
    serde_json::from_value(call.args).map_err(|e| format!("Invalid program, nothing sent: {e}"))
}

fn progress(out: &Output, token: &Value, step: usize, total: usize, ok: bool) -> Result<()> {
    out.send(
        json!({"jsonrpc":"2.0","method":"notifications/progress","params":{
            "progressToken":token, "progress":step, "total":total,
            "message":if ok {"Step returned OK"} else {"Step failed"}
        }}),
    )
}

fn stop_request(req: &Request) -> bool {
    req.method == "tools/call"
        && req
            .tool_call()
            .is_ok_and(|c| c.name == "computer" && c.args == json!({"stop":true}))
}

/// Resource requests are serviced even while a plan is running. They see
/// the last published preview and have no access to the actor or its SDK.
fn side_request(
    out: &Output,
    protocol: &mut ProtocolSession,
    viewer: &mut Viewer,
    req: Request,
) -> Result<()> {
    let Some(id) = req.id.clone() else {
        return Ok(());
    };
    let era = match protocol.validate(&req) {
        Ok(era) => era,
        Err(err) => return out.send(err),
    };
    let reply = match req.method.as_str() {
        "ping" => Response::ok(id, json!({})),
        method if method.starts_with("resources/") => viewer.request(&req, id),
        _ => Response::error(id, -32000, "A turn is in progress. No actions queued."),
    };
    out.send(mcp_wire::finish_response(era, &req.method, reply))
}

pub async fn serve(live: &mut Live, viewer: Viewer) -> Result<()> {
    let out = Output::open(io::stdout())?;
    let result = tokio::select! {
        biased;
        _ = out.closed() => Err(anyhow::anyhow!("live output closed")),
        result = requests(live, viewer, &out) => result,
    };
    // Revoke the camera and input grants before waiting for terminal
    // receipts. Dropping a sender cannot unblock a thread inside write().
    live.stop().await;
    result?;
    out.finish().await
}

async fn requests(live: &mut Live, mut viewer: Viewer, out: &Output) -> Result<()> {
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
    loop {
        let message = tokio::select! {
            message = rx.recv() => match message {
                Some(m) => m,
                None => return Ok(()),
            },
            notice = viewer.notification() => {
                out.send(notice)?;
                continue;
            }
        };
        let Ok(req) = message else {
            out.send(Response::parse_error())?;
            continue;
        };
        let Some(id) = req.id.clone() else { continue };
        let era = match protocol.validate(&req) {
            Ok(e) => e,
            Err(reply) => {
                out.send(reply)?;
                continue;
            }
        };
        let reply = match req.method.as_str() {
            "initialize" | "server/discover" => {
                let mut info = initialize_result();
                if req.method == "server/discover" {
                    info = json!({"supportedVersions":[mcp_wire::MODERN_PROTOCOL_VERSION]});
                }
                info["capabilities"] = json!({"tools":{},"resources":{"subscribe":true}});
                info["instructions"] = json!(
                    "Use computer({}) to see the authorized app. Batch known actions and stop at decisions. Views are single-use."
                );
                Response::ok(id, info)
            }
            "ping" => Response::ok(id, json!({})),
            method if method.starts_with("resources/") => viewer.request(&req, id),
            "tools/list" => Response::ok(
                id,
                program::inventory(&live.delivery_notice(), live.menus()),
            ),
            "tools/call" => {
                let turn = match parse_turn(&req) {
                    Ok(turn) => turn,
                    Err(message) => {
                        out.send(mcp_wire::finish_response(
                            era,
                            &req.method,
                            Response::error(id, -32602, message),
                        ))?;
                        continue;
                    }
                };
                let total = turn.actions.len();
                let mut log = Journal::new(total);
                let token = &req.params.as_ref().unwrap_or(&Value::Null)["_meta"]["progressToken"];
                // At most one receipt per admitted action. A viewer cannot
                // back up native dispatch by requesting per-step progress.
                let (tx, mut steps) = mpsc::channel(12);
                if token.is_string() || token.is_i64() || token.is_u64() {
                    log.progress = Some(tx);
                }
                // Keep the journal outside the future. On stop, drop the
                // in-flight call first, then revoke the target before writing
                // any response (even to a client that stopped reading).
                let interrupted = {
                    let running = live.turn(turn, &mut log);
                    tokio::pin!(running);
                    loop {
                        tokio::select! {
                            biased;
                            message = rx.recv() => match message {
                                None => return Ok(()),
                                Some(Ok(other)) if other.method == "notifications/cancelled" &&
                                    other.params.as_ref().and_then(|p| p.get("requestId")) == Some(&id) => return Ok(()),
                                Some(Ok(other)) if stop_request(&other) => break Some(other),
                                Some(Ok(other)) => side_request(out, &mut protocol, &mut viewer, other)?,
                                Some(Err(_)) => out.send(Response::parse_error())?,
                            },
                            Some((n, ok)) = steps.recv() => progress(out, token, n, total, ok)?,
                            () = &mut running => break None,
                            notice = viewer.notification() => out.send(notice)?,
                        }
                    }
                };
                if let Some(stop) = interrupted {
                    live.stop().await;
                    log.content.retain(|item| item["type"] == "text");
                    log.fail("Stopped. Check earlier actions before retrying.");
                    let receipt = log.finish(None, None);
                    out.send(mcp_wire::finish_response(
                        era,
                        &req.method,
                        Response::error_with_data(
                            id,
                            -32800,
                            "Stopped. Earlier actions may have run.",
                            Some(receipt),
                        ),
                    ))?;
                    if let Some(stop_id) = stop.id {
                        out.send(Response::ok(
                            stop_id,
                            json!({"content":[text("Stopped live session.")]}),
                        ))?;
                    }
                    return Ok(());
                }
                while let Ok((n, ok)) = steps.try_recv() {
                    progress(out, token, n, total, ok)?;
                }
                Response::ok(id, log.finish(live.view.as_ref(), live.camera.as_ref()))
            }
            _ => Response::method_not_found(id, &req.method),
        };
        out.send(mcp_wire::finish_response(era, &req.method, reply))?;
    }
}
