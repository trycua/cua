// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Shared request actor for daemon sessions and direct live MCP. Read
//! commands during an action so Stop, cancellation and previews do not
//! queue behind it. Only the compatibility edges emit raw MCP.
//!
//! With `--pid` it serves only `computer`, and a Stop, cancellation or
//! disconnect ends the session. The desktop surface adds `apps` and the
//! browser sandbox. All calls, including `recording`, go through the
//! canonical registry of the same runtime. There a Stop or cancellation
//! interrupts `computer` or `apps` and clears the selection, and the session
//! continues. A v1 connection also supports a tools-only surface. It uses
//! the daemon's ordinary call boundary, with no live selection or routers.

use super::{apps, browser, preview, program, text, Journal, Live};
use crate::proxy::Registry;
use anyhow::Result;
use cua_driver_core::{
    ipc::lanes::{
        Admitted, Commands, Dispatch, FrameWriter, Lines, Message as Event, TargetEpoch,
        MAX_COMMAND,
    },
    mcp_skills, mcp_wire,
    protocol::{initialize_result, Request, Response},
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{self, BufRead, Read};
use std::sync::Arc;
use tokio::io::{AsyncBufRead, AsyncWrite};
use tokio::sync::mpsc;

mod media;
mod output;
#[cfg(test)]
mod tests;
pub(crate) use media::to_stdio;
use output::Output;

type Message = serde_json::Result<Request>;

/// Recording remains a single registry operation per call.
struct Recording {
    tool: Value,
    actions: Vec<String>,
}

/// The registry side of the desktop surface.
pub struct Desktop {
    direct: Arc<crate::proxy::DirectTransport>,
    recording: Option<Recording>,
    browser: bool,
    // Some for the full registry. Packed sessions are the only ones
    // that expose the live actor, preview and selection tools.
    registry: Option<Registry>,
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
    Browser(browser::Request),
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

    pub fn registry(sdk: Arc<crate::sdk_adapter::SdkAdapter>, registry: Registry) -> Self {
        Self {
            direct: Arc::new(crate::proxy::DirectTransport::from_adapter(sdk)),
            registry: Some(registry),
            recording: None,
            browser: false,
        }
    }

    fn from_direct(direct: crate::proxy::DirectTransport) -> Self {
        // The policy-filtered legacy inventory gates every packed tool.
        let listed = direct.sdk.inventory();
        let tools = listed["tools"].as_array().map_or(&[][..], Vec::as_slice);
        let has = |tool: &Value, family: &str| {
            tool["capabilities"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .any(|cap| cap.starts_with(family))
        };
        let browser = tools.iter().any(|t| has(t, "browser.") || has(t, "page."));
        let members: Vec<_> = tools.iter().filter(|t| has(t, "recording.")).collect();
        let recording = (!members.is_empty()).then(|| Recording {
            tool: recording_tool(&members),
            actions: members
                .iter()
                .filter_map(|t| t["name"].as_str().map(str::to_owned))
                .collect(),
        });
        Self {
            direct: Arc::new(direct),
            recording,
            browser,
            registry: None,
        }
    }

    pub(super) fn lists(&self, name: &str) -> bool {
        self.direct.sdk.inventory()["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == name))
    }

    fn route(
        &self,
        req: &Request,
        name: &str,
        args: Value,
        live: &mut Live,
    ) -> Result<Call, String> {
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
        if name == "browser_download" {
            let pending = live
                .browser
                .pending
                .take()
                .ok_or("no pending browser download")?;
            return Ok(forward(
                name,
                pending
                    .consume(args, self.transport())
                    .map_err(|e| e.to_string())?,
            ));
        }
        if let Some(route) = self.recording.as_ref().filter(|_| name == "recording") {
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
        let id = request.id.clone().unwrap_or_default();
        let lifecycle = request
            .params
            .as_ref()
            .and_then(|p| p["name"].as_str())
            .is_some_and(crate::serve::is_session_lifecycle_tool);
        // Poll the platform registry on its own task. Some backends do
        // synchronous work before yielding, and their deep call stacks
        // must not include the entire live actor and connection dispatcher.
        let direct = self.direct.clone();
        let registry = self.registry;
        let task = tokio::spawn(async move {
            match registry {
                Some(registry) => direct.daemon_call(request, registry).await,
                None => direct.call(request, false).await,
            }
        });
        // A partially committed session transition must finish its
        // tombstone bookkeeping. Other calls abort at the next yield.
        struct Cancel(tokio::task::AbortHandle);
        impl Drop for Cancel {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _cancel = (!lifecycle).then(|| Cancel(task.abort_handle()));
        task.await
            .unwrap_or_else(|_| Response::error(id, -32603, "tool worker stopped"))
    }

    /// The connection's transport session, carried by every call on it.
    pub fn transport(&self) -> &str {
        self.direct.transport()
    }
}

fn recording_tool(members: &[&Value]) -> Value {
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
        "name":"recording",
        "description":format!(
            "Record this session's actions and screenshots. Specify a tool in action and its input in arguments, e.g. {{\"action\":\"{}\",\"arguments\":{{}}}}. Tools and required arguments: {}. The cua-driver skill documents each tool.",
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
    if desktop.is_some_and(|d| d.registry.is_some()) {
        return Value::Null; // Borrow the SDK inventory on demand.
    }
    let mut tools = program::inventory(
        live.delivery_notice(),
        live.menus(),
        live.driver.foreground,
        desktop.is_some(),
    );
    if let Some(desktop) = desktop {
        let list = tools["tools"].as_array_mut().expect("tool list");
        list.insert(
            0,
            apps::tool(
                desktop.lists("launch_app"),
                live.driver.foreground && desktop.lists("bring_to_front"),
                desktop.browser,
            ),
        );
        if desktop.browser {
            list.push(browser::tool(desktop));
        }
        if let Some(recording) = &desktop.recording {
            list.push(recording.tool.clone());
        }
        if desktop.browser
            && desktop.lists("browser_download")
            && desktop.lists(cua_driver_core::script_tool::RUN_SCRIPT_TOOL)
        {
            list.push(browser::Download::tool());
        }
    }
    tools
}

fn parse_call(req: &Request, desktop: Option<&Desktop>, live: &mut Live) -> Result<Call, String> {
    let call = req.tool_call().map_err(|_| "missing tool")?;
    match (call.name.as_str(), desktop) {
        ("computer", _) => serde_json::from_value(call.args)
            .map(Call::Turn)
            .map_err(|e| format!("Invalid program, nothing sent: {e}")),
        ("apps", Some(_)) => serde_json::from_value(call.args)
            .map(Call::Apps)
            .map_err(|e| format!("Invalid apps request, nothing sent: {e}")),
        ("browser", Some(d)) if d.browser => {
            live.browser.pending = None;
            browser::Request::parse(&call.args)
                .map(Call::Browser)
                .map_err(|e| format!("Invalid browser request, nothing sent: {e}"))
        }
        (name, Some(desktop)) => desktop.route(req, name, call.args, live),
        (_, None) => Err("unknown tool".into()),
    }
}

fn progress(out: &Output, token: &Value, step: usize, total: usize, ok: bool) -> Result<()> {
    out.event(Event::Notice(
        json!({"jsonrpc":"2.0","method":"notifications/progress","params":{
            "progressToken":token, "progress":step, "total":total,
            "message":if ok {"Step returned OK"} else {"Step failed"}
        }}),
    ))
}

fn admit(
    out: &Output,
    commands: &mut Commands,
    message: Message,
    active: Option<&Value>,
) -> Result<Dispatch> {
    let Ok(req) = message else {
        out.send(Response::parse_error())?;
        return Ok(Dispatch::Ignore);
    };
    match commands.admit(req, active) {
        Ok(dispatch) => Ok(dispatch),
        Err(reply) => {
            out.send(reply)?;
            Ok(Dispatch::Ignore)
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
    desktop: Option<&Desktop>,
    busy: bool,
    era: mcp_wire::ProtocolEra,
) -> Response {
    if let Some(d) = desktop.filter(|d| d.registry.is_some()) {
        return mcp_wire::handle_metadata_request(req, id.clone()).unwrap_or_else(|| {
            match req.method.as_str() {
                "tools/list" => Response::ok(id, d.direct.sdk.tools_list()),
                "initialize" if era == mcp_wire::ProtocolEra::Legacy => {
                    Response::ok(id, initialize_result())
                }
                "tools/call" if busy => {
                    Response::error(id, -32000, "A call is in progress. No actions queued.")
                }
                method => Response::method_not_found(id, method),
            }
        });
    }
    let browser_scripts = desktop
        .is_some_and(|d| d.browser && d.lists(cua_driver_core::script_tool::RUN_SCRIPT_TOOL));
    let desktop = desktop.is_some();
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
        "desktop/watch" | "desktop/unwatch" => viewer.request(req, id),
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
                let web = if browser_scripts {
                    "For web pages start with browser({}) and use browser scripts. "
                } else {
                    ""
                };
                info["instructions"] = json!(format!("{web}For desktop apps use apps({{}}) to list apps and apps({{\"select\":PID}}) to choose one, then computer({{}}) to see it. Batch known actions and stop at decisions. Views are single-use."));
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

fn read_async<R: AsyncBufRead + Unpin + Send + 'static>(
    input: R,
    limit: usize,
) -> mpsc::Receiver<Message> {
    let (tx, rx) = mpsc::channel(1);
    tokio::spawn(async move {
        let mut input = Lines::new(input, limit);
        loop {
            let line = tokio::select! {
                _ = tx.closed() => break,
                read = input.next() => match read { Ok(Some(line)) => line, _ => break },
            };
            if tx.send(serde_json::from_slice(&line)).await.is_err() {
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
    mut viewer: preview::Viewer,
    desktop: Option<&Desktop>,
    reader: R,
    writer: W,
    frames: Option<FrameWriter>,
) -> Result<()>
where
    R: AsyncBufRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    viewer.native = frames.is_some();
    let limit = if desktop.is_some_and(|d| d.registry.is_some()) {
        MAX_COMMAND
    } else {
        65536
    };
    let out = Output::open_async(writer, frames);
    serve_with(live, viewer, desktop, read_async(reader, limit), out).await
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
        // One allocation per session keeps the whole actor out of the
        // listener's future, including both arms of the upgrade handshake.
        result = Box::pin(requests(live, viewer, &out, desktop, rx)) => result,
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
        Call::Apps(request)
            if request.focus
                && live.driver.foreground
                && !desktop.is_some_and(|d| d.lists("bring_to_front")) =>
        {
            log.fail("focus is not enabled by the host")
        }
        Call::Browser(request) => {
            let desktop = desktop.expect("browser requires desktop surface");
            if let Err(error) = Box::pin(browser::run(live, desktop, request, log)).await {
                log.fail(error.to_string());
            }
        }
        Call::Apps(request) => match live.apps(request, desktop.is_some_and(|d| d.browser)).await {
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
    let mut protocol = Commands::default();
    let registry = desktop.filter(|d| d.registry.is_some());
    let mut observed =
        desktop.is_none() || registry.is_some_and(|d| matches!(d.registry, Some(Registry::Cli)));
    let mut guard = cua_driver_core::desktop_state::desktop().subscribe();
    let metadata = |req: &Request, id, viewer: &mut preview::Viewer, busy, era| {
        let streaming = viewer.streaming();
        let reply = answer(req, id, viewer, &tools, desktop, busy, era);
        if streaming && !viewer.streaming() {
            out.clear_preview();
        }
        out.send(mcp_wire::finish_response(era, &req.method, reply))
    };
    let mut warned = None;
    loop {
        let check = viewer.streaming() && live.ready().is_some_and(|(v, _)| Some(v.id) != warned);
        let incoming = async {
            loop {
                tokio::select! {
                    biased;
                    message = rx.recv() => return Ok::<_, anyhow::Error>(message),
                    notice = viewer.notification() => out.update(notice)?,
                }
            }
        };
        let message = tokio::select! {
            biased;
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
                out.event(Event::Interrupted { epoch: TargetEpoch(view.id), reason: reason.into() })?;
                continue;
            }
        };
        let Some(message) = message else {
            return Ok(());
        };
        let Admitted {
            request: req,
            id,
            era,
        } = match admit(out, &mut protocol, message, None)? {
            Dispatch::Request(call) | Dispatch::Stop(call) => call,
            _ => continue,
        };
        if req.method == "stop" {
            live.stop().await;
            out.epoch(0);
            out.send(mcp_wire::finish_response(
                era,
                &req.method,
                Response::ok(id, json!({"stopped":true})),
            ))?;
            if live.scoped {
                return Ok(());
            }
            continue;
        }
        if req.method != "tools/call" {
            if !observed {
                if let Some(metadata) = req.initialize_metadata() {
                    cua_driver_core::server::observe_proxy_session_started(metadata);
                    observed = true;
                }
            }
            metadata(&req, id, &mut viewer, false, era)?;
            continue;
        }
        // An interrupted worker can still be unwinding a native call.
        // The single worker holds the only additional transport reference.
        if desktop.is_some_and(|d| Arc::strong_count(&d.direct) > 1) {
            out.send(Response::error(
                id,
                -32000,
                "Previous call still stopping. No actions queued.",
            ))?;
            continue;
        }
        let token = req.params.as_ref().unwrap_or(&Value::Null)["_meta"]["progressToken"].clone();
        let method = req.method.clone();
        let streaming = req
            .params
            .as_ref()
            .is_some_and(|p| p["_meta"]["ai.cua/stream"] == true);
        let call = if let Some(d) = registry {
            if let Err(reply) =
                mcp_wire::validate_tool_call(&req, id.clone(), era, d.direct.sdk.inventory())
            {
                out.send(reply)?;
                continue;
            }
            Call::Forward(req)
        } else {
            match parse_call(&req, desktop, live) {
                Ok(call) => call,
                Err(message) => {
                    let reply = Response::error(id, -32602, message);
                    out.send(mcp_wire::finish_response(era, &req.method, reply))?;
                    continue;
                }
            }
        };
        let total = match &call {
            Call::Turn(turn) => turn.actions.len(),
            _ => 0,
        };
        if matches!(call, Call::Turn(_) | Call::Browser(_)) && streaming {
            let reply = Response::error(
                id,
                -32602,
                if cfg!(feature = "experimental-realtime") {
                    "ai.cua/stream removed; send a complete action batch"
                } else {
                    "ai.cua/stream requires the experimental-realtime feature"
                },
            );
            out.send(mcp_wire::finish_response(era, &method, reply))?;
            continue;
        }
        let mut log = Journal::new(total);
        #[cfg(feature = "experimental-realtime")]
        let push = viewer.push;
        // At most one receipt per admitted action. A viewer cannot
        // back up native dispatch by requesting per-step progress.
        let (tx, mut steps) = mpsc::channel(12);
        if total > 0 && (token.is_string() || token.is_i64() || token.is_u64()) {
            log.progress = Some(tx);
        }
        // Keep the journal outside the future. On stop, drop the
        // in-flight call first, then revoke the target before writing
        // any response (even to a client that stopped reading).
        let mut closed = false;
        let outcome = {
            let running = async {
                #[cfg(feature = "experimental-realtime")]
                if live.push != push && matches!(&call, Call::Turn(turn) if !turn.stop) {
                    for session in ["live-actor", "live-lookup"] {
                        // Native input can reveal a hidden cursor again. Keep that
                        // move within one render tick too. Zero restores automatic timing.
                        for (tool, args) in [
                            (
                                "set_agent_cursor_enabled",
                                json!({"session":session,"enabled":!push}),
                            ),
                            (
                                "set_agent_cursor_motion",
                                json!({"session":session,"glide_duration_ms":if push {1} else {0}}),
                            ),
                        ] {
                            // Cursor settings belong to the session, not the app.
                            let result = super::invoke(&live.driver, tool, args).await?;
                            anyhow::ensure!(!result.is_error, "cannot configure cursor overlay");
                        }
                    }
                    live.push = push;
                }
                Ok::<_, anyhow::Error>(run(live, call, desktop, &mut log).await)
            };
            tokio::pin!(running);
            loop {
                tokio::select! {
                    biased;
                    message = rx.recv() => {
                        let Some(message) = message else {
                            closed = true;
                            break Err(None);
                        };
                        match admit(out, &mut protocol, message, Some(&id))? {
                            Dispatch::Cancel => break Err(None),
                            Dispatch::Stop(stop) => break Err(Some(stop)),
                            Dispatch::Request(other) => {
                                metadata(&other.request, other.id, &mut viewer, true, other.era)?;
                            }
                            Dispatch::Ignore => {}
                        }
                    },
                    Some((n, ok)) = steps.recv() => progress(out, &token, n, total, ok)?,
                    reply = &mut running => break Ok(reply?),
                    notice = viewer.notification() => out.update(notice)?,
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
                out.epoch(0);
                // A cancelled call gets no reply.
                if let Some(stop) = stop {
                    log.content.retain(|item| item["type"] == "text");
                    log.fail("Stopped. Check earlier actions before retrying.");
                    let receipt = log.finish(None);
                    out.send(mcp_wire::finish_response(
                        era,
                        &method,
                        Response::error_with_data(
                            id,
                            -32800,
                            "Stopped. Earlier actions may have run.",
                            Some(receipt),
                        ),
                    ))?;
                    // Already admitted once, in its own protocol era.
                    let message = if desktop.is_some() {
                        "Stopped. Use apps to select an app."
                    } else {
                        "Stopped live session."
                    };
                    let payload = if stop.request.method == "stop" {
                        json!({"stopped":true})
                    } else {
                        json!({"content":[text(message)]})
                    };
                    let reply = match cleanup {
                        Ok(()) => Response::ok(stop.id, payload),
                        Err(error) => Response::error(stop.id, -32000, error.to_string()),
                    };
                    out.send(mcp_wire::finish_response(
                        stop.era,
                        &stop.request.method,
                        reply,
                    ))?;
                }
                if closed || live.scoped || desktop.is_none() {
                    return Ok(());
                }
                continue;
            }
        };
        while let Ok((n, ok)) = steps.try_recv() {
            progress(out, &token, n, total, ok)?;
        }
        out.epoch(live.ready().map_or(0, |(v, _)| v.id));
        let reply = reply.unwrap_or_else(|| Response::ok(id, log.finish(live.ready())));
        out.send(mcp_wire::finish_response(era, &method, reply))?;
    }
}
