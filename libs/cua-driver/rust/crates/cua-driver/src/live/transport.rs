// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Stdio transport of the live MCP surface. It speaks the same MCP wire
//! as the legacy server (`mcp_wire`), but reads requests while a call runs
//! so Stop, cancellation and previews never wait for the actor. There is
//! never a backlog of accepted calls.
//!
//! With `--pid` it serves only `computer`, and a Stop, cancellation or
//! disconnect ends the session. The desktop surface adds `apps`, and routes
//! `browser`, `recording` and the unlisted legacy tool names to the
//! canonical registry of the same runtime. There a Stop or cancellation
//! interrupts `computer` or `apps` and clears the selection, and the session
//! continues. A forwarded call is a legacy call: as in legacy MCP, it
//! finishes even when cancelled or disconnected.

use super::{apps, preview, program, text, Journal, Live};
use anyhow::Result;
use cua_driver_core::{
    mcp_skills,
    mcp_wire::{self, ProtocolEra, ProtocolSession},
    protocol::{initialize_result, Request, Response},
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{self, BufRead, Read};
use std::sync::Arc;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite};
use tokio::sync::mpsc;

mod output;
use output::Output;

type Message = serde_json::Result<Request>;

/// A packed tool that forwards to one listed registry tool per call.
struct Route {
    name: &'static str,
    tool: Value,
    actions: Vec<String>,
}

// Name, capability families and summary. Every call on the connection,
// `computer` included, carries its transport, so a recording started here
// records `computer` too.
const ROUTES: &[(&str, &[&str], &str)] = &[
    (
        "browser",
        &["browser.", "page."],
        "Inspect and act on web pages through the browser's own protocol.",
    ),
    (
        "recording",
        &["recording."],
        "Record this session's actions and screenshots.",
    ),
];

/// The registry side of the desktop surface.
pub struct Desktop {
    direct: crate::proxy::DirectTransport,
    routes: Vec<Route>,
    launch: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Routed {
    action: String,
    #[serde(default)]
    arguments: serde_json::Map<String, Value>,
}

enum Call {
    Turn(program::Turn),
    Apps(apps::Request),
    Forward(Request),
}

impl Desktop {
    pub async fn load(sdk: Arc<cua_driver_sdk::CuaDriver>) -> Result<Self> {
        let direct = crate::proxy::DirectTransport::open(sdk).await?;
        Ok(Self::from_direct(direct))
    }

    pub fn from_adapter(sdk: Arc<crate::sdk_adapter::SdkAdapter>) -> Self {
        Self::from_direct(crate::proxy::DirectTransport::from_adapter(sdk))
    }

    fn from_direct(direct: crate::proxy::DirectTransport) -> Self {
        // The policy-filtered legacy inventory gates every packed tool.
        let listed = direct.sdk.tools_list();
        let tools = listed["tools"].as_array().map_or(&[][..], Vec::as_slice);
        let routes = ROUTES
            .iter()
            .map(|(name, families, summary)| {
                let members: Vec<&Value> = tools
                    .iter()
                    .filter(|tool| {
                        tool["capabilities"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .any(|cap| families.iter().any(|family| cap.starts_with(family)))
                    })
                    .collect();
                Route {
                    name,
                    tool: router(name, summary, &members),
                    actions: members
                        .iter()
                        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
                        .collect(),
                }
            })
            .collect();
        let launch = tools.iter().any(|tool| tool["name"] == "launch_app");
        Self {
            direct,
            routes,
            launch,
        }
    }

    fn route(&self, req: &Request, name: &str, args: Value) -> Result<Call, String> {
        // The forwarded call keeps the caller's metadata, so the registry
        // admits it in the same protocol era as a legacy call.
        let meta = req.params.as_ref().and_then(|p| p.get("_meta"));
        let forward = |tool: &str, arguments: Value| {
            let mut params = json!({"name":tool,"arguments":arguments});
            if let Some(meta) = meta {
                params["_meta"] = meta.clone();
            }
            let request = Request {
                jsonrpc: "2.0".into(),
                id: req.id.clone(),
                method: "tools/call".into(),
                params: Some(params),
            };
            Call::Forward(request)
        };
        let listed = |route: &&Route| route.name == name && !route.actions.is_empty();
        if let Some(route) = self.routes.iter().find(listed) {
            let routed: Routed = serde_json::from_value(args)
                .map_err(|e| format!("Invalid {name} request, nothing sent: {e}"))?;
            if !route.actions.contains(&routed.action) {
                return Err(format!("unknown {name} action"));
            }
            return Ok(forward(&routed.action, Value::Object(routed.arguments)));
        }
        // Unlisted legacy names stay callable with their usual semantics.
        if self.direct.sdk.is_known_tool(name) {
            return Ok(forward(name, args));
        }
        Err("unknown tool".into())
    }

    async fn forward(&self, request: Request) -> Response {
        self.direct.call(request, false).await
    }

    /// The connection's transport session, carried by every call on it.
    pub fn transport(&self) -> &str {
        self.direct.transport()
    }
}

fn router(name: &str, summary: &str, members: &[&Value]) -> Value {
    let actions: Vec<_> = members.iter().map(|tool| &tool["name"]).collect();
    let signatures: Vec<String> = members
        .iter()
        .map(|tool| {
            let required: Vec<_> = tool["inputSchema"]["required"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            format!(
                "{}({})",
                tool["name"].as_str().unwrap_or_default(),
                required.join(", ")
            )
        })
        .collect();
    json!({
        "name":name,
        "description":format!(
            "{summary} action names one tool and arguments holds its input, e.g. {{\"action\":\"{}\",\"arguments\":{{}}}}. Tools and required arguments: {}. The cua-driver skill documents each tool.",
            actions.first().and_then(|a| a.as_str()).unwrap_or_default(),
            signatures.join(", ")
        ),
        "inputSchema":{"type":"object","additionalProperties":false,"required":["action"],"properties":{
            "action":{"type":"string","enum":actions},
            "arguments":{"type":"object","additionalProperties":true,"description":"Input of the selected tool."}
        }}
    })
}

fn tools(live: &Live, desktop: Option<&Desktop>) -> Value {
    let mut tools = program::inventory(
        live.delivery_notice(),
        live.menus(),
        live.driver.foreground,
        desktop.is_some(),
    );
    if let Some(desktop) = desktop {
        let list = tools["tools"].as_array_mut().expect("tool list");
        list.insert(0, apps::tool(desktop.launch));
        list.extend(
            desktop
                .routes
                .iter()
                .filter(|route| !route.actions.is_empty())
                .map(|route| route.tool.clone()),
        );
    }
    tools
}

fn parse_call(req: &Request, desktop: Option<&Desktop>) -> Result<Call, String> {
    let call = req.tool_call().map_err(|_| "missing tool")?;
    match (call.name.as_str(), desktop) {
        ("computer", _) => serde_json::from_value(call.args)
            .map(Call::Turn)
            .map_err(|e| format!("Invalid program, nothing sent: {e}")),
        ("apps", Some(_)) => serde_json::from_value(call.args)
            .map(Call::Apps)
            .map_err(|e| format!("Invalid apps request, nothing sent: {e}")),
        (name, Some(desktop)) => desktop.route(req, name, call.args),
        (_, None) => Err("unknown tool".into()),
    }
}

fn progress(out: &Output, token: &Value, step: usize, total: usize, ok: bool) -> Result<()> {
    out.send(
        json!({"jsonrpc":"2.0","method":"notifications/progress","params":{
            "progressToken":token, "progress":step, "total":total,
            "message":if ok {"Step returned OK"} else {"Step failed"}
        }}),
    )
}

fn cancels(req: &Request, id: &Value) -> bool {
    req.method == "notifications/cancelled"
        && req.params.as_ref().and_then(|p| p.get("requestId")) == Some(id)
}

fn stop_request(req: &Request) -> bool {
    req.method == "tools/call"
        && req
            .tool_call()
            .is_ok_and(|c| c.name == "computer" && c.args == json!({"stop":true}))
}

/// Answer parse and protocol errors here. Notifications have no reply.
fn admit(
    out: &Output,
    protocol: &mut ProtocolSession,
    message: Message,
) -> Result<Option<(Request, Value, ProtocolEra)>> {
    let Ok(req) = message else {
        out.send(Response::parse_error())?;
        return Ok(None);
    };
    let Some(id) = req.id.clone() else {
        return Ok(None);
    };
    match protocol.validate(&req) {
        Ok(era) => Ok(Some((req, id, era))),
        Err(reply) => {
            out.send(reply)?;
            Ok(None)
        }
    }
}

fn skill_request(req: &Request) -> bool {
    match req.method.as_str() {
        "skills/list" | "skills/get" => true,
        "resources/read" => req
            .params
            .as_ref()
            .and_then(|p| p["uri"].as_str())
            .is_some_and(|uri| uri.starts_with("skill://")),
        _ => false,
    }
}

/// Every request except a tool call. Resource reads see the last published
/// preview or the compiled-in skill pack and have no access to the actor or
/// its SDK, so they are served even while a call runs.
fn answer(
    req: &Request,
    id: Value,
    viewer: &mut preview::Viewer,
    tools: &Value,
    desktop: bool,
    busy: bool,
) -> Response {
    if desktop && skill_request(req) {
        if let Some(reply) = mcp_skills::handle(req, id.clone()) {
            return reply;
        }
    }
    match req.method.as_str() {
        "ping" => Response::ok(id, json!({})),
        "resources/list" if desktop => {
            let mut resources = vec![preview::resource()];
            resources.extend(
                mcp_skills::resources()
                    .as_array()
                    .into_iter()
                    .flatten()
                    .cloned(),
            );
            Response::ok(id, json!({"resources":resources}))
        }
        method if method.starts_with("resources/") => viewer.request(req, id),
        "tools/list" => Response::ok(id, tools.clone()),
        _ if busy => Response::error(id, -32000, "A turn is in progress. No actions queued."),
        "initialize" | "server/discover" => {
            let mut info = initialize_result();
            if req.method == "server/discover" {
                info = json!({"supportedVersions":[mcp_wire::MODERN_PROTOCOL_VERSION]});
            }
            if desktop {
                info["capabilities"] = mcp_wire::server_capabilities();
                info["capabilities"]["resources"]["subscribe"] = json!(true);
                info["instructions"] = json!(
                    "Use apps({}) to list apps and apps({\"select\":PID}) to choose one, then computer({}) to see it. Batch known actions and stop at decisions. Views are single-use."
                );
            } else {
                info["capabilities"] = json!({"tools":{},"resources":{"subscribe":true}});
                info["instructions"] = json!(
                    "Use computer({}) to see the authorized app. Batch known actions and stop at decisions. Views are single-use."
                );
            }
            Response::ok(id, info)
        }
        method => Response::method_not_found(id, method),
    }
}

fn read_stdin() -> mpsc::Receiver<Message> {
    let (tx, rx) = mpsc::channel(1);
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
            if tx.blocking_send(serde_json::from_str(&line)).is_err() {
                break;
            }
        }
    });
    rx
}

fn read_async<R: AsyncBufRead + Unpin + Send + 'static>(mut input: R) -> mpsc::Receiver<Message> {
    let (tx, rx) = mpsc::channel(1);
    tokio::spawn(async move {
        loop {
            let mut line = String::new();
            if !matches!(
                (&mut input).take(65537).read_line(&mut line).await,
                Ok(1..=65536)
            ) {
                break;
            }
            if tx.send(serde_json::from_str(&line)).await.is_err() {
                break;
            }
        }
    });
    rx
}

pub async fn serve(
    live: &mut Live,
    viewer: preview::Viewer,
    desktop: Option<&Desktop>,
) -> Result<()> {
    let out = Output::open(io::stdout())?;
    serve_with(live, viewer, desktop, read_stdin(), out).await
}

pub async fn serve_io<R, W>(
    live: &mut Live,
    viewer: preview::Viewer,
    desktop: Option<&Desktop>,
    reader: R,
    writer: W,
) -> Result<()>
where
    R: AsyncBufRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let out = Output::open_async(writer);
    serve_with(live, viewer, desktop, read_async(reader), out).await
}

async fn serve_with(
    live: &mut Live,
    viewer: preview::Viewer,
    desktop: Option<&Desktop>,
    rx: mpsc::Receiver<Message>,
    out: Output,
) -> Result<()> {
    let result = tokio::select! {
        biased;
        _ = out.closed() => Err(anyhow::anyhow!("live output closed")),
        result = requests(live, viewer, &out, desktop, rx) => result,
    };
    // Revoke the camera and input grants before waiting for terminal
    // receipts. Dropping a sender cannot unblock a thread inside write().
    live.stop().await;
    result?;
    out.finish().await
}

/// Run one admitted call. A forwarded call answers for itself; the others
/// report through the journal.
async fn run(
    live: &mut Live,
    call: Call,
    desktop: Option<&Desktop>,
    log: &mut Journal,
) -> Option<Response> {
    match call {
        Call::Turn(turn) => live.turn(turn, log).await,
        Call::Apps(request) => match live.apps(request).await {
            Ok(message) => log.push(message),
            Err(error) => log.fail(error.to_string()),
        },
        Call::Forward(request) => {
            return Some(
                desktop
                    .expect("forwarded call requires desktop surface")
                    .forward(request)
                    .await,
            )
        }
    }
    None
}

async fn requests(
    live: &mut Live,
    mut viewer: preview::Viewer,
    out: &Output,
    desktop: Option<&Desktop>,
    mut rx: mpsc::Receiver<Message>,
) -> Result<()> {
    let tools = tools(live, desktop);
    let mut protocol = ProtocolSession::default();
    let mut observed = desktop.is_none();
    #[cfg(feature = "experimental-realtime")]
    let mut guard = cua_driver_core::desktop_state::desktop().subscribe();
    #[cfg(feature = "experimental-realtime")]
    let mut warned = None;
    loop {
        #[cfg(feature = "experimental-realtime")]
        let check = viewer.push && live.ready().is_some_and(|(v, _)| Some(v.id) != warned);
        let incoming = async {
            loop {
                tokio::select! {
                    message = rx.recv() => return Ok::<_, anyhow::Error>(message),
                    notice = viewer.notification() => out.send(notice)?,
                }
            }
        };
        #[cfg(feature = "experimental-realtime")]
        let message = tokio::select! {
            message = incoming => message?,
            _ = async {
                if let Some((_, camera)) = live.ready() {
                    tokio::select! {
                        _ = guard.structure_changed(std::time::Duration::from_millis(80)) => {}
                        _ = camera.wait_for_end() => {}
                    }
                }
            }, if check => {
                let Some((view, camera)) = live.ready() else { continue };
                let windows = live.windows(&mut Journal::new(0)).await;
                let reason = if !windows.is_ok_and(|w| super::stable(&live.windows, &w, view.window)) {
                    "structure"
                } else if camera.ended() {
                    "stream_ended"
                } else {
                    continue;
                };
                warned = Some(view.id);
                out.send(json!({"jsonrpc":"2.0","method":"notifications/cua/interrupt",
                    "params":{"view":view.id,"reason":reason}}))?;
                continue;
            }
        };
        #[cfg(not(feature = "experimental-realtime"))]
        let message = incoming.await?;
        let Some(message) = message else {
            return Ok(());
        };
        let Some((req, id, era)) = admit(out, &mut protocol, message)? else {
            continue;
        };
        if req.method != "tools/call" {
            if !observed {
                if let Some(metadata) = req.initialize_metadata() {
                    cua_driver_core::server::observe_proxy_session_started(metadata);
                    observed = true;
                }
            }
            let reply = answer(&req, id, &mut viewer, &tools, desktop.is_some(), false);
            out.send(mcp_wire::finish_response(era, &req.method, reply))?;
            continue;
        }
        let call = match parse_call(&req, desktop) {
            Ok(call) => call,
            Err(message) => {
                let reply = Response::error(id, -32602, message);
                out.send(mcp_wire::finish_response(era, &req.method, reply))?;
                continue;
            }
        };
        let total = match &call {
            Call::Turn(turn) => turn.actions.len(),
            _ => 0,
        };
        if matches!(call, Call::Turn(_)) {
            let streaming = req
                .params
                .as_ref()
                .is_some_and(|p| p["_meta"]["ai.cua/stream"] == true);
            if streaming {
                let reply = Response::error(
                    id,
                    -32602,
                    if cfg!(feature = "experimental-realtime") {
                        "ai.cua/stream removed; send a complete action batch"
                    } else {
                        "ai.cua/stream requires the experimental-realtime feature"
                    },
                );
                out.send(mcp_wire::finish_response(era, &req.method, reply))?;
                continue;
            }
            #[cfg(feature = "experimental-realtime")]
            if live.push != viewer.push && !matches!(&call, Call::Turn(turn) if turn.stop) {
                for session in ["live-actor", "live-lookup"] {
                    // Native input can reveal a hidden cursor again. Keep that
                    // move within one render tick too. Zero restores automatic timing.
                    for (tool, args) in [
                        (
                            "set_agent_cursor_enabled",
                            json!({"session":session,"enabled":!viewer.push}),
                        ),
                        (
                            "set_agent_cursor_motion",
                            json!({"session":session,"glide_duration_ms":if viewer.push {1} else {0}}),
                        ),
                    ] {
                        // Cursor settings belong to the session, not the app.
                        let result = super::invoke(&live.driver, tool, args).await?;
                        anyhow::ensure!(!result.is_error, "cannot configure cursor overlay");
                    }
                }
                live.push = viewer.push;
            }
        }
        let mut log = Journal::new(total);
        let token = req.params.as_ref().unwrap_or(&Value::Null)["_meta"]["progressToken"].clone();
        // At most one receipt per admitted action. A viewer cannot
        // back up native dispatch by requesting per-step progress.
        let (tx, mut steps) = mpsc::channel(12);
        if token.is_string() || token.is_i64() || token.is_u64() {
            log.progress = Some(tx);
        }
        let interruptible = !matches!(call, Call::Forward(..));
        let mut closed = false;
        // Keep the journal outside the future. On stop, drop the
        // in-flight call first, then revoke the target before writing
        // any response (even to a client that stopped reading).
        let outcome = {
            let running = run(live, call, desktop, &mut log);
            tokio::pin!(running);
            loop {
                tokio::select! {
                    biased;
                    message = rx.recv(), if !closed => match message {
                        None if interruptible => {
                            closed = true;
                            break Err(None);
                        }
                        None => closed = true,
                        Some(Ok(other)) if cancels(&other, &id) => if interruptible {
                            break Err(None);
                        },
                        Some(Ok(other)) if interruptible && stop_request(&other) => break Err(Some(other)),
                        Some(message) => if let Some((other, other_id, other_era)) = admit(out, &mut protocol, message)? {
                            let reply = answer(&other, other_id, &mut viewer, &tools, desktop.is_some(), true);
                            out.send(mcp_wire::finish_response(other_era, &other.method, reply))?;
                        },
                    },
                    Some((n, ok)) = steps.recv() => progress(out, &token, n, total, ok)?,
                    reply = &mut running => break Ok(reply),
                    notice = viewer.notification() => out.send(notice)?,
                }
            }
        };
        let reply = match outcome {
            Ok(reply) => reply,
            Err(stop) => {
                live.stop().await;
                // Dropping the request revoked further input. A native
                // worker may still own a button release and a focus loan.
                let cleanup = cua_driver_core::desktop_state::desktop()
                    .drain_cancelled()
                    .await;
                if let Err(error) = &cleanup {
                    log.fail(error.to_string());
                    tracing::warn!(%error, "desktop cleanup after cancellation");
                }
                // A cancelled call gets no reply.
                if let Some(stop) = stop {
                    log.content.retain(|item| item["type"] == "text");
                    log.fail("Stopped. Check earlier actions before retrying.");
                    let receipt = log.finish(None);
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
                    // The Stop is answered in its own protocol era.
                    if let Some((stop, stop_id, stop_era)) = admit(out, &mut protocol, Ok(stop))? {
                        let message = if desktop.is_some() {
                            "Stopped. Use apps to select an app."
                        } else {
                            "Stopped live session."
                        };
                        let reply = match cleanup {
                            Ok(()) => Response::ok(stop_id, json!({"content":[text(message)]})),
                            Err(error) => Response::error(stop_id, -32000, error.to_string()),
                        };
                        out.send(mcp_wire::finish_response(stop_era, &stop.method, reply))?;
                    }
                }
                if closed || desktop.is_none() {
                    return Ok(());
                }
                continue;
            }
        };
        while let Ok((n, ok)) = steps.try_recv() {
            progress(out, &token, n, total, ok)?;
        }
        let reply = reply.unwrap_or_else(|| Response::ok(id, log.finish(live.ready())));
        out.send(mcp_wire::finish_response(era, &req.method, reply))?;
        if closed {
            return Ok(());
        }
    }
}
