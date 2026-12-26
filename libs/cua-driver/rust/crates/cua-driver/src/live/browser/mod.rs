// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Browser batches share the live actor, target checks, journal and camera.
//! Page code runs in the selected renderer. No caller can supply the transport,
//! connection, profile grant or DevTools session.

mod page;
mod request;
mod session;

use super::{camera::Capture, transport::Desktop, Journal, Live, State};
use anyhow::{ensure, Context, Result};
pub(super) use request::{tool, Request};
use request::{ClickTarget, ScrollDirection, ScrollStep, Step, TypeStep};
use serde_json::{json, Value};
use session::{error_code, is_forbidden};
pub(super) use session::{Access, Session};
use std::time::Duration;
use tokio::time::timeout;

struct Host<'a> {
    live: &'a mut Live,
    desktop: &'a Desktop,
    log: &'a mut Journal,
    dirty_tabs: bool,
}

pub(super) async fn run(live: &mut Live, desktop: &Desktop, request: Request, log: &mut Journal) {
    let mut host = Host {
        live,
        desktop,
        log,
        dirty_tabs: false,
    };
    if let Err(error) = host.attach(&request).await {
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
        if !matches!(step, Step::Tab { .. }) {
            let pid = self.live.browser.attached()?.driver.target.pid;
            if pid == self.live.driver.target.pid && self.live.ready().is_some() {
                self.live.clear_native().await;
                self.live.state = State::Idle;
            }
            self.dirty_tabs = true;
        }
        match step {
            Step::Tab { tab } => {
                self.select_tab(&tab).await?;
                Ok(Value::String(tab))
            }
            Step::Eval { eval } => self.eval(&eval).await,
            Step::Navigate { navigate } => self.navigate(&navigate).await,
            Step::Click { click } => self.click(click).await,
            Step::Type { input } => self.type_text(input).await,
            Step::Scroll { scroll } => self.scroll(scroll).await,
            Step::Cdp { cdp, params } => {
                // Keep images out of the text log and apply the requested size limit.
                ensure!(cdp != "Page.captureScreenshot", "Use image:true with optional format, quality and max_width for a scaled screenshot.");
                let mut receipt = self.page_call(&cdp, Value::Object(params)).await?;
                Ok(if receipt["interrupted_by_navigation"] == true {
                    json!("navigated")
                } else if receipt["result"] == json!({}) {
                    json!("ok")
                } else {
                    receipt["result"].take()
                })
            }
        }
    }

    async fn eval(&self, code: &str) -> Result<Value> {
        let evaluate = |expression: &str, repl: bool| {
            self.page_call(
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

    async fn navigate(&self, url: &str) -> Result<Value> {
        let sent = self.page_call("Page.navigate", json!({"url":url}));
        let receipt = timeout(Duration::from_secs(10), sent)
            .await
            .context("navigate timed out. Check the page for effects or an open dialog.")??;
        if receipt["result"]["loaderId"].is_string() {
            // The new document may begin to load after the reply. A tab command
            // waits for a document that is loading.
            let settle = self.page_call("Page.getFrameTree", json!({}));
            let _ = timeout(Duration::from_secs(5), settle).await;
        }
        Ok(json!("navigated"))
    }

    /// Send input events in turn, until one makes the page leave its document.
    /// Returns whether one did.
    async fn input(&self, method: &str, events: impl IntoIterator<Item = Value>) -> Result<bool> {
        for event in events {
            let receipt = self.page_call(method, event).await?;
            if receipt["interrupted_by_navigation"] == true {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn click(&self, target: ClickTarget) -> Result<Value> {
        let (x, y) = match target {
            ClickTarget::Point { x, y } => (x, y),
            ClickTarget::Selector { selector } => {
                self.center(self.find(&selector).await?, &selector).await?
            }
        };
        Ok(match self.click_at(x, y).await? {
            true => json!("navigated"),
            false => json!(format!("({x:.0}, {y:.0})")),
        })
    }

    async fn click_at(&self, x: f64, y: f64) -> Result<bool> {
        let button = |kind, held| json!({"type":kind, "x":x, "y":y, "button":"left", "buttons":held, "clickCount":1});
        let events = [
            json!({"type":"mouseMoved", "x":x, "y":y}),
            button("mousePressed", 1),
            button("mouseReleased", 0),
        ];
        self.input("Input.dispatchMouseEvent", events).await
    }

    async fn type_text(&self, step: TypeStep) -> Result<Value> {
        if let Some(selector) = &step.selector {
            let node = self.find(selector).await?;
            self.scroll_to(node).await?;
            let focused = self.page_call("DOM.focus", json!({"nodeId":node})).await;
            if tolerated(focused)?.is_none() {
                let (x, y) = self.center(node, selector).await?;
                if self.click_at(x, y).await? {
                    return Ok(json!("navigated"));
                }
            }
        }
        let mut left = false;
        if step.replace {
            // The editing command also works in a background window, where the
            // shortcut alone does nothing.
            let modifiers = if cfg!(target_os = "macos") { 4 } else { 2 };
            let select = json!({"key":"a", "code":"KeyA", "windowsVirtualKeyCode":65,
                "modifiers":modifiers});
            let delete = json!({"key":"Backspace", "code":"Backspace", "windowsVirtualKeyCode":8});
            let event = |mut key: Value, kind| {
                key["type"] = json!(kind);
                key
            };
            let mut select_down = event(select.clone(), "rawKeyDown");
            select_down["commands"] = json!(["selectAll"]);
            let events = [
                select_down,
                event(select, "keyUp"),
                event(delete.clone(), "rawKeyDown"),
                event(delete, "keyUp"),
            ];
            left = self.input("Input.dispatchKeyEvent", events).await?;
        }
        if !left && !step.text.is_empty() {
            let text = json!({"text":step.text});
            left = self.input("Input.insertText", [text]).await?;
        }
        Ok(json!(if left { "navigated" } else { "ok" }))
    }

    async fn scroll(&self, step: ScrollStep) -> Result<Value> {
        let (x, y) = match step.x.zip(step.y) {
            Some(at) => at,
            None => self.viewport_center().await?,
        };
        let by = step.amount.unwrap_or(400.0);
        let (right, down) = match step.direction {
            ScrollDirection::Up => (0.0, -by),
            ScrollDirection::Down => (0.0, by),
            ScrollDirection::Left => (-by, 0.0),
            ScrollDirection::Right => (by, 0.0),
        };
        let wheel = json!({"type":"mouseWheel", "x":x, "y":y, "deltaX":right, "deltaY":down});
        let left = self.input("Input.dispatchMouseEvent", [wheel]).await?;
        Ok(json!(if left { "navigated" } else { "ok" }))
    }

    /// The first element that matches, as a DOM node id.
    async fn find(&self, selector: &str) -> Result<i64> {
        let node = |id: &Value| id.as_i64().filter(|id| *id > 0);
        let document = self.page_call("DOM.getDocument", json!({"depth":0}));
        let root = node(&document.await?["result"]["root"]["nodeId"])
            .context("Could not read document root node")?;
        let query = json!({"nodeId":root, "selector":selector});
        let found = self.page_call("DOM.querySelector", query).await?;
        node(&found["result"]["nodeId"])
            .with_context(|| format!("No element matches selector {selector:?}"))
    }

    async fn scroll_to(&self, node: i64) -> Result<()> {
        let scroll = self.page_call("DOM.scrollIntoViewIfNeeded", json!({"nodeId":node}));
        tolerated(scroll.await).map(drop)
    }

    /// Where to click an element, after scrolling to it.
    async fn center(&self, node: i64, selector: &str) -> Result<(f64, f64)> {
        self.scroll_to(node).await?;
        let node = json!({"nodeId":node});
        let quads = self.page_call("DOM.getContentQuads", node.clone()).await;
        let quads = tolerated(quads)?.unwrap_or_default();
        let mut quads = quads["result"]["quads"].as_array().into_iter().flatten();
        if let Some(center) = quads.find_map(quad_center) {
            return Ok(center);
        }
        let model = self.page_call("DOM.getBoxModel", node).await?;
        let model = &model["result"]["model"];
        quad_center(&model["content"])
            .or_else(|| quad_center(&model["border"]))
            .with_context(|| format!("Element {selector:?} is not visible or has zero size"))
    }

    async fn viewport_center(&self) -> Result<(f64, f64)> {
        let metrics = self.page_call("Page.getLayoutMetrics", json!({})).await;
        let metrics = tolerated(metrics)?.unwrap_or_default();
        let viewports = ["cssVisualViewport", "visualViewport", "layoutViewport"];
        let center = viewports.iter().find_map(|name| {
            let size = |side| {
                let size = metrics["result"][name][side].as_f64();
                size.filter(|size| *size > 0.0)
            };
            Some((size("clientWidth")? / 2.0, size("clientHeight")? / 2.0))
        });
        Ok(center.unwrap_or((400.0, 300.0)))
    }
}

/// The outcome of a command a step can do without. Only a refusal that would
/// also stop the rest of the step ends it.
fn tolerated(outcome: Result<Value>) -> Result<Option<Value>> {
    let stops = |error: &anyhow::Error| {
        is_forbidden(error)
            || matches!(
                error_code(error),
                Some(
                    "background_unavailable"
                        | "browser_action_unavailable"
                        | "browser_binding_stale"
                        | "browser_tab_not_found"
                        | "double_escape_abort"
                )
            )
    };
    match outcome {
        Ok(value) => Ok(Some(value)),
        Err(error) if stops(&error) => Err(error),
        Err(_) => Ok(None),
    }
}

/// The middle of four corners, unless they enclose nothing.
fn quad_center(quad: &Value) -> Option<(f64, f64)> {
    let corners = quad.as_array()?.iter().map(Value::as_f64);
    let corners: Vec<f64> = corners.collect::<Option<_>>()?;
    let [x1, y1, x2, y2, x3, y3, x4, y4] = corners[..] else {
        return None;
    };
    let middle = |side: [f64; 4]| {
        let flat = side.iter().all(|at| *at == side[0]);
        (!flat).then(|| side.iter().sum::<f64>() / 4.0)
    };
    Some((middle([x1, x2, x3, x4])?, middle([y1, y2, y3, y4])?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_step_goes_on_after_a_failed_command_but_not_after_a_refusal() {
        for code in [
            "authorization_required",
            "authorization_declined",
            "authorization_canceled",
            "authorization_expired",
            "authorization_scope_mismatch",
            "authorization_host_failed",
            "permission_denied",
            "bounded_resource_outside_manifest",
            "browser_origin_outside_scope",
        ] {
            let refusal = session::refusal(code);
            assert!(is_forbidden(&refusal), "{code}");
            assert!(tolerated(Err(refusal)).is_err(), "{code}");
        }
        for code in ["browser_action_unavailable", "double_escape_abort"] {
            let refusal = session::refusal(code);
            assert!(!is_forbidden(&refusal), "{code}");
            assert!(tolerated(Err(refusal)).is_err(), "{code}");
        }
        for code in ["command_failed", "invalid_arguments", "top_level_await"] {
            let failure = session::refusal(code);
            assert!(!is_forbidden(&failure), "{code}");
            assert!(tolerated(Err(failure)).unwrap().is_none(), "{code}");
        }
        let plain = anyhow::anyhow!("plain");
        assert!(!is_forbidden(&plain));
        assert!(tolerated(Err(plain)).unwrap().is_none());
    }

    #[test]
    fn an_element_is_clicked_in_the_middle_of_its_corners() {
        let center = |quad| quad_center(&quad);
        assert_eq!(
            center(json!([10, 20, 110, 20, 110, 60, 10, 60])),
            Some((60.0, 40.0))
        );
        // No width, no height, and too few corners.
        assert_eq!(center(json!([10, 20, 10, 20, 10, 60, 10, 60])), None);
        assert_eq!(center(json!([10, 20, 110, 20, 110, 20, 10, 20])), None);
        assert_eq!(center(json!([10, 20, 30, 40])), None);
    }
}
