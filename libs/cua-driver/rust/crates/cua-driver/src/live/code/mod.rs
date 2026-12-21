// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The opt-in script adapter. The registry admits run_script and
//! every underlying operation. The actor, never the script, owns delivery,
//! process lifetimes, the outstanding native view and browser capabilities.

mod browser;
mod download;
mod native;
mod observation;
mod preflight;

use super::{call, invoke, structured, target, Driver, Journal, Live, State};
use anyhow::{bail, ensure, Context, Result};
use async_trait::async_trait;
use cua_driver_core::script_tool::{
    adapter::{self, HostError, ScriptApi, ScriptHost},
    RUN_SCRIPT_TOOL,
};
use cua_driver_sdk::ToolResult;
pub(super) use download::Download;
use observation::{Observation, Options};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    script: Option<String>,
    view: Option<u64>,
}

pub(super) fn tool(foreground: bool) -> Value {
    let delivery = if foreground {
        "Foreground input can move the pointer and change focus."
    } else {
        "Background input. Use set for fields and native combo boxes without focusing them."
    };
    // Warm the immutable method table before accepting a script.
    preflight::factory();
    json!({
        "name":"computer",
        "description":format!("// {delivery}\n{}", preflight::contract()),
        "annotations":{"readOnlyHint":false,"destructiveHint":true,"openWorldHint":true},
        "inputSchema":{"type":"object","additionalProperties":false,"properties":{
            "script":{"type":"string","minLength":1,"maxLength":16384,
                "description":"Omit for apps. After attach(), use DOM refs or {name,role} for page actions, native:true for browser UI. Request snapshot({image:true}) for pixels."},
            "view":{"type":"integer","minimum":1,"description":"Last native view ID, required for row or pixel input from the previous reply."}
        }}
    })
}

#[derive(Clone)]
pub(super) struct Window {
    target: Arc<target::Target>,
    id: u64,
    title: String,
    browser: Option<browser::Binding>,
    epoch: Option<u64>,
}

impl Window {
    fn info(&self, handle: usize) -> Value {
        json!({"handle":handle,"pid":self.target.pid,"window_id":self.id,"title":self.title})
    }

    fn same(&self, other: &Window) -> bool {
        self.target.pid == other.target.pid && self.id == other.id
    }
}

struct Host<'a> {
    live: &'a mut Live,
    log: &'a mut Journal,
    handles: Vec<Window>,
    active: Option<usize>,
    view: Option<u64>,
    // Reuse the last explicit observation only while no later call can
    // change the window. Read-only app and clipboard queries can follow it.
    observation: Option<Observation>,
    capture: super::camera::Capture,
    extra: Option<Value>,
    native: bool,
    // Script-local delivery state. An observed transition ends the old
    // handle's authority, even when the script catches a later exception.
    transitioned: bool,
    visual: bool,
    edit_deadline: Option<tokio::time::Instant>,
    desktop: &'a super::transport::Desktop,
    download: Option<Download>,
}

pub(super) async fn run(
    live: &mut Live,
    request: Request,
    log: &mut Journal,
    desktop: &super::transport::Desktop,
) {
    live.pending_download = None;
    if let Some(epoch) = request.view {
        if !live
            .ready()
            .is_some_and(|(view, camera)| view.id == epoch && !camera.ended())
        {
            return log
                .fail("Stale view. Call cua.window().snapshot() before using rows or pixels.");
        }
    }
    let script = request.script.unwrap_or_else(|| "return cua.apps()".into());
    let driver = live.driver.clone();
    let mut host = Host {
        live,
        log,
        handles: vec![],
        active: None,
        view: request.view,
        observation: None,
        capture: super::camera::Capture::default(),
        extra: None,
        native: false,
        transitioned: false,
        visual: true,
        edit_deadline: None,
        desktop,
        download: None,
    };
    let api = ScriptApi {
        factory: preflight::factory(),
        prepare: preflight::prepare,
    };
    let result = cua_driver_core::desktop_state::request(adapter::with_api(
        api,
        &mut host,
        invoke(&driver, RUN_SCRIPT_TOOL, json!({"script":script})),
    ))
    .await;
    match result {
        Ok(Ok(reply)) => host.report(&reply),
        Ok(Err(error)) => host.log.fail(error.to_string()),
        Err(error) => {
            // Focus cleanup is part of delivery. It may fail after input
            // was sent. Publish no new view and never replay the action.
            host.live.stop().await;
            return host
                .log
                .fail(format!("{error}. Inspect earlier effects before retrying."));
        }
    }
    if let Err(error) = host.finish().await {
        host.live.stop().await;
        host.log.fail(format!(
            "Final observation unavailable: {error}. Check earlier effects before retrying."
        ));
    } else if !host.log.failed {
        if let Some(download) = host.download {
            host.log.push(format!(
                "Pending host approval. Call browser_download with {}",
                download.request
            ));
            host.live.pending_download = Some(download);
        }
    }
    if host.log.content.is_empty() {
        host.log.push("OK");
    }
}

#[async_trait]
impl ScriptHost for Host<'_> {
    async fn call(&mut self, op: &str, args: Value) -> Result<Value, HostError> {
        // A pending download can only come from the last call of a
        // successful script. A new operation could change its target.
        self.download = None;
        let handle = args["handle"].as_u64().map(|n| n as usize);
        let args = args["args"]
            .as_array()
            .ok_or_else(|| HostError::new("expected arguments", "invalid_args"))?;
        preflight::validate(op, handle.is_some(), args)
            .map_err(|e| HostError::new(e, "invalid_args"))?;
        self.log.begin_script(op);
        let result = self.dispatch(op, handle, args).await;
        self.log.end_script(result.is_ok());
        result.map_err(|e| HostError::new(e.to_string(), "driver_error"))
    }
}

fn arg(args: &[Value], n: usize) -> &Value {
    args.get(n).unwrap_or(&Value::Null)
}

fn string(value: &Value) -> Result<&str> {
    value.as_str().context("expected a string")
}

fn checked(reply: ToolResult) -> Result<ToolResult> {
    if reply.is_error {
        let reason = reply.text.lines().next().unwrap_or("operation refused");
        bail!("{}", reason.chars().take(500).collect::<String>())
    }
    Ok(reply)
}

impl Host<'_> {
    fn report(&mut self, reply: &ToolResult) {
        let data = structured(reply).unwrap_or_default();
        if let Some(lines) = data["console"].as_array() {
            for line in lines.iter().filter_map(Value::as_str) {
                self.log.push(line);
            }
        }
        if reply.is_error {
            self.log
                .fail(reply.text.lines().next().unwrap_or("script failed"));
        } else if !data["value"].is_null()
            && self
                .download
                .as_ref()
                .is_none_or(|d| d.request != data["value"])
            && self
                .observation
                .as_ref()
                .is_none_or(|o| o.snapshot != data["value"])
        {
            let value = &data["value"];
            let rendered = value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string());
            self.log.push(clip(&rendered));
        }
    }

    async fn finish(&mut self) -> Result<()> {
        if let Some(extra) = self.extra.take() {
            self.log.content.push(extra);
        }
        let Some(index) = self.active else {
            return Ok(());
        };
        if self.download.is_some() {
            // A new DOM snapshot would invalidate the pending ref.
            self.live.selected = Some(self.handles[index].clone());
            return Ok(());
        }
        if !self.native {
            if let Some(choices) = self.handles[index]
                .browser
                .as_ref()
                .and_then(browser::Binding::choices)
            {
                self.live.selected = Some(self.handles[index].clone());
                self.log.push(format!(
                    "Choose tab(id) from {}",
                    clip(&choices.to_string())
                ));
                return Ok(());
            }
        }
        if self.native && self.observation.is_some() {
            let now = self.live.windows(self.log).await?;
            if !super::stable(&self.live.windows, &now, self.handles[index].id)
                || self
                    .live
                    .ready()
                    .is_none_or(|(_, c)| c.ended() || c.fault().is_some())
            {
                self.observation = None;
            }
        }
        if self.observation.is_none() {
            let options = Options {
                native: self.native,
                capture: self.capture,
                ..Options::default()
            };
            self.observe(index, options).await?;
        }
        if let Some(active) = self.active {
            self.live.selected = Some(self.handles[active].clone());
        }
        if let Some(observation) = self.observation.take() {
            observation.publish(self.log).await?;
        }
        Ok(())
    }

    fn driver(&self) -> &Driver {
        &self.live.driver
    }

    fn delivery(&self) -> &'static str {
        if self.driver().foreground {
            "foreground"
        } else {
            "background"
        }
    }

    async fn use_window(&mut self, index: usize) -> Result<()> {
        let window = self.handles.get(index).context("invalid window handle")?;
        window.target.verify()?;
        let changed = self
            .active
            .map(|i| &self.handles[i])
            .or(self.live.selected.as_ref())
            .is_none_or(|old| !window.same(old) || old.target.verify().is_err());
        if changed {
            self.edit_deadline = None;
            self.live.stop().await;
            self.live.state = State::Idle;
            self.live.driver.target = window.target.clone();
            self.view = None;
        }
        if self.active != Some(index) {
            self.observation = None;
            self.capture = super::camera::Capture::default();
            self.native = false;
        }
        self.active = Some(index);
        Ok(())
    }

    async fn bind(&mut self, mut window: Window) -> Result<Value> {
        if let Some(i) = self
            .active
            .filter(|&i| self.handles[i].same(&window) && self.handles[i].target.verify().is_ok())
        {
            return Ok(self.handles[i].info(i));
        }
        if let Some(old) = self
            .live
            .selected
            .as_ref()
            .filter(|old| old.same(&window) && old.target.verify().is_ok())
        {
            window.browser = old.browser.clone();
            window.epoch = self.view;
        }
        let index = self.handles.len();
        self.handles.push(window);
        self.use_window(index).await?;
        Ok(self.handles[index].info(index))
    }

    async fn dispatch(&mut self, op: &str, handle: Option<usize>, args: &[Value]) -> Result<Value> {
        let first = arg(args, 0);
        ensure!(
            !self.transitioned || matches!(op, "apps" | "read"),
            "window changed. Inspect the new view and use cua.window() in the next script"
        );
        let Some(index) = handle else {
            return match op {
                "apps" => self.apps().await,
                "window" => {
                    if first.is_null() {
                        if let Some(i) = self.active {
                            return Ok(self.handles[i].info(i));
                        }
                        if let Some(window) = self.live.selected.clone() {
                            return self.bind(window).await;
                        }
                    }
                    let window = self.resolve(first).await?;
                    self.bind(window).await
                }
                "launch" => {
                    let launch = native::launch_args(string(first)?, arg(args, 1))?;
                    self.observation = None;
                    let reply = checked(invoke(self.driver(), "launch_app", launch).await?)?;
                    let pid = structured(&reply)?["pid"]
                        .as_u64()
                        .context("app launched without a known PID, use cua.apps()")?;
                    let window = self.launched(pid).await?;
                    self.bind(window).await
                }
                "sleep" => {
                    let ms = first
                        .as_u64()
                        .filter(|&n| n <= 30_000)
                        .context("sleep needs 0 to 30000 ms")?;
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                    self.observation = None;
                    Ok(Value::Null)
                }
                "read" => {
                    let reply = checked(
                        invoke(
                            self.driver(),
                            "clipboard_read",
                            json!({"include_text":true}),
                        )
                        .await?,
                    )?;
                    Ok(structured(&reply)?["text"].clone())
                }
                "write" => {
                    self.observation = None;
                    checked(
                        invoke(
                            self.driver(),
                            "clipboard_write",
                            json!({"text":string(first)?}),
                        )
                        .await?,
                    )?;
                    Ok(Value::Null)
                }
                "desktop" => self.desktop(first).await,
                _ => bail!("unknown cua method"),
            };
        };
        self.use_window(index).await?;
        self.observation = None;
        let browser = self.handles[index].browser.is_some();
        match op {
            "snapshot" => {
                let options = Options::parse(first)?;
                self.observe(index, options).await
            }
            "query" | "waitFor" => {
                self.query(index, first, (op == "waitFor").then(|| arg(args, 1)))
                    .await
            }
            "attach" => self.attach(index, first).await,
            "tabs" | "tab" | "goto" | "select" | "upload" | "dialog" | "download" => {
                self.native = false;
                self.page(index, op, args).await
            }
            _ if browser && browser::dom_input(op, args) => {
                self.native = false;
                self.page(index, op, args).await
            }
            _ => {
                self.native = true;
                self.native_input(index, op, args).await
            }
        }
    }
}

fn clip(text: &str) -> String {
    if text.chars().nth(8000).is_some() {
        format!(
            "{}… [truncated]",
            text.chars().take(8000).collect::<String>()
        )
    } else {
        text.to_owned()
    }
}
