// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Browser batches share the live actor, target checks, journal and camera.
//! Page code runs in the selected renderer. No caller can supply the transport,
//! connection, profile grant or DevTools session.

mod binding;
mod discovery;
mod page;
mod request;

use super::{
    call, call_browser_view, camera::Capture, invoke, structured, transport::Desktop, Driver,
    Journal, Live, State,
};
use anyhow::{bail, ensure, Context, Result};
use binding::{error_code, Attachment};
pub(super) use cua_driver_core::browser::access::Access;
use cua_driver_sdk::ToolResult;
pub(super) use request::{tool, Request};
use request::{ClickTarget, ScrollDirection, ScrollStep, Step, TypeStep};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;
use tokio::time::timeout;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum IsolatedKey {
    Anonymous,
    Named(String),
}

#[derive(Default)]
pub(super) struct Session {
    state: Attachment,
    next_id: u64,
    isolated_pids: HashMap<IsolatedKey, u32>,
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
        if !matches!(step, Step::Tab { .. })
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
            Step::Navigate { navigate } => self.navigate(&navigate).await,
            Step::Click { click } => self.click(click).await,
            Step::Type { input } => self.type_text(input).await,
            Step::Scroll { scroll } => self.scroll(scroll).await,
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

    async fn navigate(&self, url: &str) -> Result<Value> {
        let receipt = timeout(
            Duration::from_secs(10),
            self.cdp_receipt("Page.navigate", json!({"url": url})),
        )
        .await
        .context("navigate timed out. Check the page for effects or an open dialog.")??;
        if receipt["interrupted_by_navigation"] == true {
            return Ok(json!("navigated"));
        }
        // `browser_cdp` already awaits `Pages::settled` around each command.
        // If `Page.navigate` started a new document load (`loaderId`), issue a
        // cheap `Page.getFrameTree` to absorb any trailing `frameStartedLoading`
        // event within the engine's bounded settle window.
        if receipt["result"]["loaderId"].is_string() {
            let _ = timeout(
                Duration::from_secs(5),
                self.cdp_receipt("Page.getFrameTree", json!({})),
            )
            .await;
        }
        Ok(json!("navigated"))
    }

    async fn click(&self, target: ClickTarget) -> Result<Value> {
        let (x, y) = match target {
            ClickTarget::Point { x, y } => (x, y),
            ClickTarget::Selector { selector } => {
                let node_id = self.resolve_selector(&selector).await?;
                self.element_center(node_id, &selector).await?
            }
        };
        if self.dispatch_click(x, y).await? {
            return Ok(json!("navigated"));
        }
        Ok(json!(format!("({x:.0}, {y:.0})")))
    }

    async fn dispatch_click(&self, x: f64, y: f64) -> Result<bool> {
        let moved = self
            .cdp_receipt(
                "Input.dispatchMouseEvent",
                json!({"type": "mouseMoved", "x": x, "y": y}),
            )
            .await?;
        if moved["interrupted_by_navigation"] == true {
            return Ok(true);
        }
        let pressed = self
            .cdp_receipt(
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mousePressed",
                    "x": x,
                    "y": y,
                    "button": "left",
                    "buttons": 1,
                    "clickCount": 1
                }),
            )
            .await?;
        if pressed["interrupted_by_navigation"] == true {
            return Ok(true);
        }
        let released = self
            .cdp_receipt(
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseReleased",
                    "x": x,
                    "y": y,
                    "button": "left",
                    "buttons": 0,
                    "clickCount": 1
                }),
            )
            .await?;
        Ok(released["interrupted_by_navigation"] == true)
    }

    async fn type_text(&self, input: TypeStep) -> Result<Value> {
        if let Some(selector) = &input.selector {
            let node_id = self.resolve_selector(selector).await?;
            self.best_effort_scroll_into_view(node_id).await?;
            if let Err(error) = self
                .cdp_receipt("DOM.focus", json!({"nodeId": node_id}))
                .await
            {
                if is_policy_or_blocking_error(&error) {
                    return Err(error);
                }
                let (x, y) = self.element_center(node_id, selector).await?;
                if self.dispatch_click(x, y).await? {
                    return Ok(json!("navigated"));
                }
            }
        }
        if input.replace {
            // CDP modifiers: Alt=1, Ctrl=2, Meta=4, Shift=8. `commands` asks
            // Chromium to run the editing command directly, including in
            // background windows where OS menu shortcuts do not fire.
            let select_all_mod = if cfg!(target_os = "macos") { 4 } else { 2 };
            for event_type in ["rawKeyDown", "keyUp"] {
                let mut params = json!({
                    "type": event_type,
                    "modifiers": select_all_mod,
                    "key": "a",
                    "code": "KeyA",
                    "windowsVirtualKeyCode": 65
                });
                if event_type == "rawKeyDown" {
                    params["commands"] = json!(["selectAll"]);
                }
                let receipt = self.cdp_receipt("Input.dispatchKeyEvent", params).await?;
                if receipt["interrupted_by_navigation"] == true {
                    return Ok(json!("navigated"));
                }
            }
            for event_type in ["rawKeyDown", "keyUp"] {
                let receipt = self
                    .cdp_receipt(
                        "Input.dispatchKeyEvent",
                        json!({
                            "type": event_type,
                            "key": "Backspace",
                            "code": "Backspace",
                            "windowsVirtualKeyCode": 8
                        }),
                    )
                    .await?;
                if receipt["interrupted_by_navigation"] == true {
                    return Ok(json!("navigated"));
                }
            }
        }
        if !input.text.is_empty() {
            let receipt = self
                .cdp_receipt("Input.insertText", json!({"text": input.text}))
                .await?;
            if receipt["interrupted_by_navigation"] == true {
                return Ok(json!("navigated"));
            }
        }
        Ok(json!("ok"))
    }

    async fn scroll(&self, scroll: ScrollStep) -> Result<Value> {
        let (x, y) = match (scroll.x, scroll.y) {
            (Some(x), Some(y)) => (x, y),
            _ => self.viewport_center().await?,
        };
        let amount = scroll.amount.unwrap_or(400.0);
        let (delta_x, delta_y) = match scroll.direction {
            ScrollDirection::Up => (0.0, -amount),
            ScrollDirection::Down => (0.0, amount),
            ScrollDirection::Left => (-amount, 0.0),
            ScrollDirection::Right => (amount, 0.0),
        };
        let receipt = self
            .cdp_receipt(
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseWheel",
                    "x": x,
                    "y": y,
                    "deltaX": delta_x,
                    "deltaY": delta_y
                }),
            )
            .await?;
        if receipt["interrupted_by_navigation"] == true {
            return Ok(json!("navigated"));
        }
        Ok(json!("ok"))
    }

    async fn resolve_selector(&self, selector: &str) -> Result<i64> {
        let doc = self
            .cdp_receipt("DOM.getDocument", json!({"depth": 0}))
            .await?;
        let root_id = doc["result"]["root"]["nodeId"]
            .as_i64()
            .filter(|&id| id > 0)
            .context("Could not read document root node")?;
        let found = self
            .cdp_receipt(
                "DOM.querySelector",
                json!({"nodeId": root_id, "selector": selector}),
            )
            .await?;
        let node_id = found["result"]["nodeId"].as_i64().unwrap_or(0);
        ensure!(node_id > 0, "No element matches selector {selector:?}");
        Ok(node_id)
    }

    async fn best_effort_scroll_into_view(&self, node_id: i64) -> Result<()> {
        if let Err(error) = self
            .cdp_receipt("DOM.scrollIntoViewIfNeeded", json!({"nodeId": node_id}))
            .await
        {
            if is_policy_or_blocking_error(&error) {
                return Err(error);
            }
        }
        Ok(())
    }

    async fn element_center(&self, node_id: i64, selector: &str) -> Result<(f64, f64)> {
        self.best_effort_scroll_into_view(node_id).await?;
        match self
            .cdp_receipt("DOM.getContentQuads", json!({"nodeId": node_id}))
            .await
        {
            Ok(reply) => {
                if let Some(center) = reply["result"]["quads"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find_map(quad_center)
                {
                    return Ok(center);
                }
            }
            Err(error) if is_policy_or_blocking_error(&error) => return Err(error),
            Err(_) => {}
        }
        let model = self
            .cdp_receipt("DOM.getBoxModel", json!({"nodeId": node_id}))
            .await?;
        quad_center(&model["result"]["model"]["content"])
            .or_else(|| quad_center(&model["result"]["model"]["border"]))
            .with_context(|| format!("Element {selector:?} is not visible or has zero size"))
    }

    async fn viewport_center(&self) -> Result<(f64, f64)> {
        match self.cdp_receipt("Page.getLayoutMetrics", json!({})).await {
            Ok(reply) => {
                let result = &reply["result"];
                let center = ["cssVisualViewport", "visualViewport", "layoutViewport"]
                    .iter()
                    .find_map(|key| {
                        let w = result[key]["clientWidth"].as_f64().filter(|&v| v > 0.0)?;
                        let h = result[key]["clientHeight"].as_f64().filter(|&v| v > 0.0)?;
                        Some((w / 2.0, h / 2.0))
                    });
                Ok(center.unwrap_or((400.0, 300.0)))
            }
            Err(error) if is_policy_or_blocking_error(&error) => Err(error),
            Err(_) => Ok((400.0, 300.0)),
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

fn is_policy_or_blocking_error(error: &anyhow::Error) -> bool {
    match error_code(error) {
        Some(code) if code.starts_with("authorization_") => true,
        Some(
            "background_unavailable"
            | "browser_action_unavailable"
            | "browser_binding_stale"
            | "browser_tab_not_found"
            | "browser_origin_outside_scope"
            | "bounded_resource_outside_manifest"
            | "permission_denied",
        ) => true,
        _ => false,
    }
}

fn quad_center(quad: &Value) -> Option<(f64, f64)> {
    let coords: Vec<f64> = quad
        .as_array()?
        .iter()
        .map(|v| v.as_f64().filter(|f| f.is_finite()))
        .collect::<Option<_>>()?;
    if coords.len() != 8 {
        return None;
    }
    let xs = [coords[0], coords[2], coords[4], coords[6]];
    let ys = [coords[1], coords[3], coords[5], coords[7]];
    let (min_x, max_x) = xs
        .iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), &v| {
            (lo.min(v), hi.max(v))
        });
    let (min_y, max_y) = ys
        .iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), &v| {
            (lo.min(v), hi.max(v))
        });
    if max_x <= min_x || max_y <= min_y {
        return None;
    }
    Some((xs.iter().sum::<f64>() / 4.0, ys.iter().sum::<f64>() / 4.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorization_refusals_are_blocking_errors() {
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
            let err = binding::refusal(code, "blocked");
            assert!(is_policy_or_blocking_error(&err), "{code}");
        }
        for code in ["command_failed", "invalid_arguments", "top_level_await"] {
            let err = binding::refusal(code, "transient");
            assert!(!is_policy_or_blocking_error(&err), "{code}");
        }
        assert!(!is_policy_or_blocking_error(&anyhow::anyhow!("plain")));
    }

    #[test]
    fn quad_center_returns_centroid_for_non_empty_quad() {
        assert_eq!(
            quad_center(&json!([10, 20, 110, 20, 110, 60, 10, 60])),
            Some((60.0, 40.0))
        );
        // Zero-width, zero-height, and wrong-length quads are rejected.
        assert_eq!(quad_center(&json!([10, 20, 10, 20, 10, 60, 10, 60])), None);
        assert_eq!(
            quad_center(&json!([10, 20, 110, 20, 110, 20, 10, 20])),
            None
        );
        assert_eq!(quad_center(&json!([10, 20, 30, 40])), None);
    }
}
