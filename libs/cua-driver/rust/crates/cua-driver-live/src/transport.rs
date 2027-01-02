// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Shared request actor for daemon sessions and direct live MCP. Read
//! commands during an action so Stop, cancellation and previews do not
//! queue behind it. Only the compatibility edges emit raw MCP.
//!
//! With `--pid` it serves only `computer`, and a Stop, cancellation or
//! disconnect ends the session. The desktop surface adds `apps` and `browser`.
//! A Stop or cancellation interrupts the live turn and clears the selection
//! while keeping the desktop session open. A named session also keeps its
//! selection and view between connections.

use super::{apps, browser, preview, program, text, Journal, Live};
use crate::{identity::Transport, SdkAdapter};
use anyhow::Result;
use cua_driver_core::{
    image_defaults::ImageDefaults,
    ipc::lanes::{
        too_long, Admitted, Commands, Dispatch, FrameWriter, Input, Lines, Message as Event,
        TargetEpoch, MAX_COMMAND,
    },
    mcp_skills, mcp_wire,
    protocol::{initialize_result, Request, Response},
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

/// What the desktop surface offers beyond `computer`.
pub struct Desktop {
    transport: Transport,
    pub(super) browser: Option<browser::Access>,
}

enum Call {
    Turn(program::Turn),
    Apps(apps::Request),
    Browser(browser::Request),
}

impl Desktop {
    pub async fn load(sdk: Arc<cua_driver_sdk::CuaDriver>) -> Result<Self> {
        Ok(Self::from_adapter(SdkAdapter::load(sdk).await?))
    }

    pub fn from_adapter(sdk: Arc<SdkAdapter>) -> Self {
        let transport = Transport::attach(sdk);
        // The policy-filtered inventory of primitives gates every tool.
        let mut desktop = Self {
            transport,
            browser: None,
        };
        if desktop.lists("get_browser_state") && desktop.lists("browser_cdp") {
            let policy = desktop.transport.sdk.policy();
            desktop.browser = Some(browser::Access::new(
                desktop.lists("browser_prepare"),
                policy,
            ));
        }
        desktop
    }

    pub(super) fn lists(&self, name: &str) -> bool {
        self.transport.sdk.inventory()["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == name))
    }

    /// The connection's transport session, carried by every call on it.
    pub fn transport(&self) -> &str {
        self.transport.id()
    }
}

fn tools(desktop: Option<&Desktop>) -> Value {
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
        _ => Err("unknown tool".into()),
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
) -> Response {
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
    let reply = answer(req, id, viewer, tools, desktop, busy).await;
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
    mut viewer: preview::Viewer,
    desktop: Option<&Desktop>,
) -> Result<()> {
    let out = Output::open(io::stdout())?;
    let result = serve_with(live, &mut viewer, desktop, read_stdin(), &out).await;
    finish(live, result, out).await
}

/// Revoke the camera and input before waiting for terminal receipts. Dropping
/// a sender cannot unblock a thread inside write().
async fn finish(live: &mut Live, result: Result<()>, out: Output) -> Result<()> {
    live.stop().await;
    result?;
    out.finish().await
}

/// Serve one connection. A `parked` session keeps its app and view for the
/// next one, unless this connection broke off in the middle of a call.
pub async fn serve_io<R, W>(
    live: &mut Live,
    viewer: &mut preview::Viewer,
    desktop: Option<&Desktop>,
    reader: R,
    writer: W,
    frames: Option<FrameWriter>,
    parked: bool,
) -> Result<()>
where
    R: AsyncBufRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    viewer.native = frames.is_some();
    let out = Output::open_async(writer, frames);
    let result = serve_with(live, viewer, desktop, read_async(reader), &out).await;
    viewer.rest();
    if parked && result.is_ok() {
        return out.finish().await;
    }
    finish(live, result, out).await
}

async fn serve_with(
    live: &mut Live,
    viewer: &mut preview::Viewer,
    desktop: Option<&Desktop>,
    rx: mpsc::Receiver<Message>,
    out: &Output,
) -> Result<()> {
    tokio::select! {
        biased;
        _ = out.closed() => Err(anyhow::anyhow!("live output closed")),
        // One allocation per session keeps the whole actor out of the
        // listener's future, including both arms of the upgrade handshake.
        result = Box::pin(requests(live, viewer, out, desktop, rx)) => result,
    }
}

/// Run one admitted call. It reports through the journal.
async fn run(live: &mut Live, call: Call, desktop: Option<&Desktop>, log: &mut Journal) {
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
            Ok((message, data)) => {
                log.push(message);
                log.apps = data;
            }
            Err(error) => log.fail(error.to_string()),
        },
    }
}

async fn requests(
    live: &mut Live,
    viewer: &mut preview::Viewer,
    out: &Output,
    desktop: Option<&Desktop>,
    mut rx: mpsc::Receiver<Message>,
) -> Result<()> {
    let tools = tools(desktop);
    let mut protocol = Commands::default();
    let mut observed = desktop.is_none();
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
            send_metadata(out, &req, id, viewer, &tools, desktop, false, era).await?;
            continue;
        }
        let token = req.params.as_ref().unwrap_or(&Value::Null)["_meta"]["progressToken"].clone();
        let method = req.method.clone();
        let streaming = req
            .params
            .as_ref()
            .is_some_and(|p| p["_meta"]["ai.cua/stream"] == true);
        let call = {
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
                run(live, call, desktop, &mut log).await;
                Ok::<_, anyhow::Error>(())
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
                                    viewer,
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
                    done = &mut running => { done?; break Ok(()); }
                    notice = viewer.notification() => out.update(notice)?,
                }
            }
        };
        match outcome {
            Ok(()) => {}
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
                    let receipt = log.finish(None, None);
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
        }
        while let Ok((n, ok)) = steps.try_recv() {
            progress(out, &token, n, total, ok)?;
        }
        out.epoch(live.ready().map_or(0, |(v, _)| v.id));
        if live.driver.text_only {
            log.withhold_images();
        }
        let images = std::mem::take(&mut log.images);
        let attachments = if images.is_empty() {
            media::Attachments::Forwarded
        } else {
            media::Attachments::Images(images)
        };
        let receipt = log.finish(live.ready(), live.desktop_view());
        let reply = Response::ok(id, receipt);
        out.send_with(mcp_wire::finish_response(era, &method, reply), attachments)?;
    }
}
