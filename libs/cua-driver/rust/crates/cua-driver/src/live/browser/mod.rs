// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Browser batches share the live actor, target checks, journal and camera.
//! Page code runs in the selected renderer. No caller can supply the transport,
//! connection, profile grant or DevTools session.

mod binding;
mod discovery;
mod page;
mod request;

use super::{call, camera::Capture, structured, transport::Desktop, Driver, Journal, Live, State};
use anyhow::{bail, ensure, Context, Result};
use binding::{error_code, Attachment};
use cua_driver_sdk::ToolResult;
pub(super) use discovery::Access;
use request::Step;
pub(super) use request::{tool, Request};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::time::timeout;

#[derive(Default)]
pub(super) struct Session {
    state: Attachment,
    next_id: u64,
}

fn string(value: &Value) -> Result<&str> {
    value.as_str().context("expected a string")
}

struct Host<'a> {
    live: &'a mut Live,
    desktop: &'a Desktop,
    log: &'a mut Journal,
    dirty_tabs: bool,
}

// Keep the authorization preflight in apps identical to the attach request.
fn profile_args(mut anchor: Value, foreground: bool) -> Value {
    anchor["strategy"] = json!({"kind":"existing_profile"});
    anchor["delivery_mode"] = json!(if foreground {
        "foreground"
    } else {
        "background"
    });
    anchor
}

pub(super) async fn run(live: &mut Live, desktop: &Desktop, request: Request, log: &mut Journal) {
    let mut host = Host {
        live,
        desktop,
        log,
        dirty_tabs: false,
    };
    if let Err(error) = host.attach(request.selector.as_ref()).await {
        host.fail("attach", None, error);
        return;
    }
    if let Err(error) = host.execute(request.tab, request.steps).await {
        host.fail("tab", None, error);
    }
    // Preserve receipts and show partial effects even after a failed step.
    if let Err(error) = host
        .observe_turn(request.query.as_deref(), request.capture)
        .await
    {
        host.fail("observe", None, error);
    }
}

impl Host<'_> {
    fn fail(&mut self, phase: &str, index: Option<usize>, error: anyhow::Error) {
        let code = error_code(&error).unwrap_or(phase);
        let label = index.map_or_else(|| phase.to_owned(), |i| format!("Step {i} ({phase})"));
        self.log
            .browser_failure(code, index, format!("{label}: {error}"));
    }

    async fn execute(&mut self, tab: Option<String>, steps: Vec<Step>) -> Result<()> {
        if let Some(id) = tab {
            self.select_tab(&id).await?;
        }
        let mut remaining = 8000;
        for (i, step) in steps.into_iter().enumerate() {
            let name = step.name();
            self.log.begin_step(name);
            let result = self.dispatch(step).await;
            self.log.receipt(result.is_ok());
            match result {
                Ok(value) => {
                    let value = page::render_value(&value, remaining.min(4000));
                    remaining = remaining.saturating_sub(value.chars().count());
                    self.log.push(format!("{}. {name}: {value}", i + 1));
                }
                Err(error) => {
                    self.fail(name, Some(i + 1), error);
                    break;
                }
            }
        }
        Ok(())
    }

    async fn observe_turn(&mut self, query: Option<&str>, capture: Option<Capture>) -> Result<()> {
        if self.dirty_tabs {
            self.refresh_tabs().await?;
        }
        let view = self.observe(query).await?;
        self.log.push(view);
        if let Some(capture) = capture {
            let image = self.capture_image(capture).await?;
            self.log.content.push(image);
        }
        Ok(())
    }

    async fn dispatch(&mut self, step: Step) -> Result<Value> {
        // Even page JavaScript can change the screen. Invalidate a native
        // input anchor on this PID before dispatch, including on cancellation.
        if matches!(step, Step::Eval { .. } | Step::Cdp { .. })
            && self.binding()?.driver.target.pid == self.live.driver.target.pid
            && self.live.ready().is_some()
        {
            self.live.clear_native().await;
            self.live.state = State::Idle;
        }
        self.dirty_tabs |= !matches!(step, Step::Tab { .. });
        match step {
            Step::Tab { tab } => {
                self.select_tab(&tab).await?;
                Ok(Value::String(tab))
            }
            Step::Eval { eval } => self.eval(&eval).await,
            Step::Cdp { cdp, params } => {
                // Keep images out of the text log and apply the requested size limit.
                ensure!(cdp != "Page.captureScreenshot", "Use image:true with optional format, quality and max_width for a scaled screenshot.");
                let mut receipt = self.cdp_receipt(&cdp, Value::Object(params)).await?;
                if receipt["interrupted_by_navigation"] == true {
                    return Ok(json!("navigated"));
                }
                let result = receipt["result"].take();
                if result.as_object().is_some_and(|object| object.is_empty()) {
                    Ok(json!("ok"))
                } else {
                    Ok(result)
                }
            }
        }
    }

    async fn eval(&self, code: &str) -> Result<Value> {
        let evaluate = |expression: &str, repl: bool| {
            self.cdp_receipt(
                "Runtime.evaluate",
                json!({
                    "expression":expression, "returnByValue":true, "awaitPromise":true,
                    "userGesture":true, "replMode":repl, "timeout":4000
                }),
            )
        };
        let call = async {
            // REPL mode supports top-level await, but changes how Chrome
            // unwraps an ordinary promise. Use it only after a parse refusal.
            let result = match evaluate(code, false).await {
                Err(e) if error_code(&e) == Some("top_level_await") => evaluate(code, true).await,
                result => result,
            };
            match result {
                Err(e) if error_code(&e) == Some("illegal_return") => {
                    evaluate(&format!("(async () => {{\n{code}\n}})()"), false).await
                }
                result => result,
            }
        };
        let mut receipt = timeout(Duration::from_secs(5), call)
            .await
            .context("eval timed out. Check the page for effects or an open dialog.")??;
        if receipt["interrupted_by_navigation"] == true {
            return Ok(json!("navigated"));
        }
        let mut value = receipt["result"]["result"].take();
        Ok(if let Some(raw) = value.get_mut("value") {
            raw.take()
        } else {
            value["unserializableValue"]
                .as_str()
                .or_else(|| value["description"].as_str())
                .unwrap_or("undefined")
                .into()
        })
    }
}
