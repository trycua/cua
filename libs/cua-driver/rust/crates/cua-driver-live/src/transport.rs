// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Shared request actor for daemon sessions and direct live MCP. Read
//! commands during an action so Stop, cancellation and previews do not
//! queue behind it. Only the compatibility edges emit raw MCP.
//!
//! With `--pid` it serves only `computer`, and a Stop, cancellation or
//! disconnect ends the session. The desktop surface adds `apps` and `browser`.
//! All three share the runtime's registry. A Stop or
//! cancellation interrupts the live turn and clears the selection while
//! keeping the desktop session open. A v1 tools-only connection uses
//! the daemon's ordinary call boundary, with no live selection or routers.

use super::{apps, browser, preview, program, text, Journal, Live};
use crate::{
    direct::{DirectTransport, Registry},
    SdkAdapter,
};
use anyhow::Result;
use cua_driver_core::{
    image_defaults::ImageDefaults,
    ipc::lanes::{
        too_long, Admitted, Commands, Dispatch, FrameWriter, Input, Lines, Message as Event,
        TargetEpoch, MAX_COMMAND,
    },
    mcp_skills, mcp_wire,
    protocol::{initialize_result, Request, Response},
    restrictions::DesktopGrant,
};
use serde_json::{json, Value};
use std::io::{self, BufRead, Read};
use std::sync::Arc;
use tokio::io::{AsyncBufRead, AsyncWrite};
use tokio::sync::mpsc;

mod media;
mod output;
#[cfg(test)]
mod tests;
pub(crate) use media::{encode_image, to_stdio, Encoded};
use output::Output;

/// A request, or the reply to a line that holds none.
type Message = Result<Request, Response>;

fn parse(line: &[u8]) -> Message {
    serde_json::from_slice(line).map_err(|_| Response::parse_error())
}

/// The registry side of the desktop surface.
pub struct Desktop {
    direct: Arc<DirectTransport>,
    pub(super) browser: Option<browser::Access>,
    // Some for the full registry. Packed sessions are the only ones
    // that expose the live actor, preview and selection tools.
    registry: Option<Registry>,
    // What a packed client may do with the whole display through the
    // registry tools it calls by name. Core checks it.
    display: DesktopGrant,
}

enum Call {
    Turn(program::Turn),
    Apps(apps::Request),
    Browser(browser::Request),
    Forward(Request),
}

impl Desktop {
    pub async fn load(sdk: Arc<cua_driver_sdk::CuaDriver>, display: DesktopGrant) -> Result<Self> {
        let direct = DirectTransport::open(sdk).await?;
        Ok(Self::from_direct(direct, display))
    }

    pub fn from_adapter(sdk: Arc<SdkAdapter>, display: DesktopGrant) -> Self {
        Self::from_direct(DirectTransport::from_adapter(sdk), display)
    }

    pub fn registry(sdk: Arc<SdkAdapter>, registry: Registry) -> Self {
        Self {
            direct: Arc::new(DirectTransport::from_adapter(sdk)),
            registry: Some(registry),
            browser: None,
            display: DesktopGrant::default(),
        }
    }

    fn from_direct(direct: DirectTransport, display: DesktopGrant) -> Self {
        // The policy-filtered legacy inventory gates every packed tool.
        let listed = direct.sdk.inventory();
        let tools = listed["tools"].as_array().map_or(&[][..], Vec::as_slice);
        let lists = |name: &str| tools.iter().any(|t| t["name"] == name);
        let browser = if lists("get_browser_state") && lists("browser_cdp") {
            browser::Access::configured(lists("browser_prepare"))
        } else {
            None
        };
        Self {
            direct: Arc::new(direct),
            browser,
            registry: None,
            display,
        }
    }

    pub(super) fn lists(&self, name: &str) -> bool {
        self.direct.sdk.inventory()["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == name))
    }

    fn route(&self, req: &Request, name: &str, args: Value) -> Result<Call, String> {
        // Packed clients must use live tab selection and policy checks.
        if name.starts_with("browser_")
            || name == "get_browser_state"
            || !self.direct.sdk.is_known_tool(name)
        {
            return Err("unknown tool".into());
        }
        // Preserve the protocol era when forwarding unlisted registry calls.
        let mut params = json!({"name":name,"arguments":args});
        if let Some(meta) = req.params.as_ref().and_then(|p| p.get("_meta")) {
            params["_meta"] = meta.clone();
        }
        Ok(Call::Forward(Request {
            jsonrpc: "2.0".into(),
            id: req.id.clone(),
            method: "tools/call".into(),
            params: Some(params),
        }))
    }

    async fn forward(&self, request: Request) -> (Response, Option<Encoded>) {
        let id = request.id.clone().unwrap_or_default();
        let name = request.params.as_ref().and_then(|p| p["name"].as_str());
        let lifecycle = name.is_some_and(crate::dispatch::is_session_lifecycle_tool);
        let screenshot = matches!(name, Some("get_window_state" | "get_desktop_state"))
            && !matches!(self.registry, Some(Registry::Mcp { text_only: true }));
        // Poll the platform registry on its own task. Some backends do
        // synchronous work before yielding, and their deep call stacks
        // must not include the entire live actor and connection dispatcher.
        let direct = self.direct.clone();
        let (registry, display) = (self.registry, self.display);
        let task = tokio::spawn(async move {
            let call = async {
                match registry {
                    Some(registry) => direct.daemon_call(request, registry).await,
                    None => display.scope(direct.call(request, false)).await,
                }
            };
            if screenshot {
                cua_driver_core::desktop_state::Dispatch::with_binary_screenshot(call).await
            } else {
                (call.await, None)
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
            .unwrap_or_else(|_| (Response::error(id, -32603, "tool worker stopped"), None))
    }

    /// The connection's transport session, carried by every call on it.
    pub fn transport(&self) -> &str {
        self.direct.transport()
    }
}

fn tools(desktop: Option<&Desktop>) -> Value {
    if desktop.is_some_and(|d| d.registry.is_some()) {
        return Value::Null; // Borrow the SDK inventory on demand.
    }
    // Advertise the platform surface independently of the connection's
    // foreground grant. Check that grant again at dispatch.
    let mut tools = program::inventory(super::os::menus(true), desktop.is_some());
    if let Some(desktop) = desktop {
        let list = tools["tools"].as_array_mut().expect("tool list");
        list.insert(
            0,
            apps::tool(desktop.lists("launch_app"), desktop.browser.is_some()),
        );
        if desktop.browser.is_some() {
            list.push(browser::tool());
        }
    }
    tools
}

fn parse_call(
    req: &Request,
    desktop: Option<&Desktop>,
    image: ImageDefaults,
) -> Result<Call, String> {
    let call = req.tool_call().map_err(|_| "missing tool")?;
    match (call.name.as_str(), desktop) {
        ("computer", _) => serde_json::from_value(call.args)
            .map(Call::Turn)
            .map_err(|e| format!("Invalid program, nothing sent: {e}")),
        ("apps", Some(_)) => serde_json::from_value(call.args)
            .map(Call::Apps)
            .map_err(|e| format!("Invalid apps request, nothing sent: {e}")),
        ("browser", Some(d)) if d.browser.is_some() => browser::Request::parse(&call.args, image)
            .map(Call::Browser)
            .map_err(|e| format!("Invalid browser request, nothing sent: {e}")),
        (name, Some(desktop)) => desktop.route(req, name, call.args),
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
    match message.and_then(|req| commands.admit(req, active)) {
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
async fn answer(
    req: &Request,
    id: Value,
    viewer: &mut preview::Viewer,
    tools: &Value,
    desktop: Option<&Desktop>,
    busy: bool,
    era: mcp_wire::ProtocolEra,
) -> Response {
    if let Some(d) = desktop.filter(|d| d.registry.is_some()) {
        if let Some(reply) = mcp_wire::handle_metadata_request(req, id.clone()) {
            return reply;
        }
        return match req.method.as_str() {
            "tools/list" => Response::ok(id, d.direct.sdk.tools_list().await),
            "initialize" if era == mcp_wire::ProtocolEra::Legacy => {
                Response::ok(id, initialize_result())
            }
            "tools/call" if busy => {
                Response::error(id, -32000, "A call is in progress. No actions queued.")
            }
            method => Response::method_not_found(id, method),
        };
    }
    let browser = desktop.and_then(|d| d.browser.as_ref());
    let desktop = desktop.is_some();
    if desktop && skill_request(req) {
        if let Some(reply) = mcp_skills::handle_packed(req, id.clone()) {
            return reply;
        }
    }
    match req.method.as_str() {
        "ping" => Response::ok(id, json!({})),
        "resources/list" if desktop => {
            let mut resources = vec![preview::resource()];
            resources.extend(
                mcp_skills::packed_resources()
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
                info["instructions"] = json!(if let Some(access) = browser {
                    access.instructions()
                } else {
                    "Select a PID with apps, then use computer."
                });
            } else {
                info["capabilities"] = json!({"tools":{},"resources":{"subscribe":true}});
                info["instructions"] = json!("Use computer for the authorized app.");
            }
            Response::ok(id, info)
        }
        method => Response::method_not_found(id, method),
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_metadata(
    out: &Output,
    req: &Request,
    id: Value,
    viewer: &mut preview::Viewer,
    tools: &Value,
    desktop: Option<&Desktop>,
    busy: bool,
    era: mcp_wire::ProtocolEra,
) -> Result<()> {
    if req.method == "resources/read"
        && !desktop.is_some_and(|d| d.registry.is_some())
        && req
            .params
            .as_ref()
            .is_some_and(|p| p["uri"] == preview::URI)
    {
        if let Some(frame) = viewer.read().await {
            let reply = mcp_wire::finish_response(era, &req.method, frame.resource(id));
            return out.send_with(reply, media::Attachments::Preview(frame.payload));
        }
    }
    let streaming = viewer.streaming();
    let reply = answer(req, id, viewer, tools, desktop, busy, era).await;
    if streaming && !viewer.streaming() {
        out.clear_preview();
    }
    out.send(mcp_wire::finish_response(era, &req.method, reply))
}

/// The blocking form of [`Lines::next_input`]. A last line needs no newline.
fn read_message(input: &mut impl BufRead) -> io::Result<Option<Message>> {
    let mut line = Vec::new();
    input
        .by_ref()
        .take(MAX_COMMAND as u64)
        .read_until(b'\n', &mut line)?;
    if line.len() == MAX_COMMAND && !line.ends_with(b"\n") {
        input.skip_until(b'\n')?;
        return Ok(Some(Err(too_long())));
    }
    Ok((!line.is_empty()).then(|| parse(&line)))
}

fn read_stdin() -> mpsc::Receiver<Message> {
    let (tx, rx) = mpsc::channel(1);
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        while let Ok(Some(message)) = read_message(&mut input) {
            if tx.blocking_send(message).is_err() {
                break;
            }
        }
    });
    rx
}

fn read_async<R: AsyncBufRead + Unpin + Send + 'static>(input: R) -> mpsc::Receiver<Message> {
    let (tx, rx) = mpsc::channel(1);
    tokio::spawn(async move {
        let mut input = Lines::new(input, MAX_COMMAND);
        loop {
            let message = tokio::select! {
                _ = tx.closed() => break,
                read = input.next_input() => match read {
                    Ok(Some(Input::Line(line))) => parse(&line),
                    Ok(Some(Input::TooLong)) => Err(too_long()),
                    _ => break,
                },
            };
            if tx.send(message).await.is_err() {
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
    let out = Output::open_async(writer, frames);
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
        Call::Browser(request) => {
            let desktop = desktop.expect("browser requires desktop surface");
            Box::pin(browser::run(live, desktop, request, log)).await;
        }
        Call::Apps(request) => match live
            .apps(request, desktop.expect("apps requires desktop surface"))
            .await
        {
            Ok(message) => log.push(message),
            Err(error) => log.fail(error.to_string()),
        },
        Call::Forward(request) => {
            let (reply, image) = desktop
                .expect("forwarded call requires desktop surface")
                .forward(request)
                .await;
            log.images.extend(image);
            return Some(reply);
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
    let tools = tools(desktop);
    let mut protocol = Commands::default();
    let registry = desktop.filter(|d| d.registry.is_some());
    let mut observed =
        desktop.is_none() || registry.is_some_and(|d| matches!(d.registry, Some(Registry::Cli)));
    let desktop_state = cua_driver_core::desktop_state::desktop();
    let mut seen = desktop_state.snapshot();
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
                        _ = desktop_state.structure_changed(&mut seen, std::time::Duration::from_millis(80)) => {}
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
                    cua_driver_core::server::observe_session_started(metadata);
                    observed = true;
                }
            }
            send_metadata(out, &req, id, &mut viewer, &tools, desktop, false, era).await?;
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
            match parse_call(&req, desktop, live.driver.image) {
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
            Call::Browser(request) => request.len(),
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
                        let result = super::invoke(
                            &live.driver,
                            "set_agent_cursor",
                            json!({"session":session, "enabled":!push}),
                        )
                        .await?;
                        anyhow::ensure!(!result.is_error, "cannot configure cursor overlay");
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
                                send_metadata(
                                    out,
                                    &other.request,
                                    other.id,
                                    &mut viewer,
                                    &tools,
                                    desktop,
                                    true,
                                    other.era,
                                )
                                .await?;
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
        let attachments = if log.images.is_empty() {
            media::Attachments::Forwarded
        } else {
            media::Attachments::Images(std::mem::take(&mut log.images))
        };
        let reply = reply.unwrap_or_else(|| Response::ok(id, log.finish(live.ready())));
        out.send_with(mcp_wire::finish_response(era, &method, reply), attachments)?;
    }
}
