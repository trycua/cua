// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Feature-gated live MCP host for one explicitly authorized process.
//! All desktop operations go through the native Rust SDK and its tool checks.

mod camera;
mod program;
mod transport;

use anyhow::{bail, ensure, Context, Result};
use camera::Camera;
use cua_driver_sdk::{CuaDriver, ToolResult};
use program::{Turn, View};
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::time::Instant;

type Driver = Arc<CuaDriver>;
type Windows = BTreeMap<u64, Value>;

async fn call(driver: &Driver, name: &str, args: Value) -> Result<ToolResult> {
    Ok(driver.call_tool(name.into(), args.to_string()).await?)
}

fn structured(reply: &ToolResult) -> Result<Value> {
    Ok(serde_json::from_str(
        reply
            .structured_json
            .as_deref()
            .context("missing driver data")?,
    )?)
}

fn image(reply: &ToolResult) -> Result<Value> {
    let [frame] = reply.images.as_slice() else {
        bail!("no unique frame")
    };
    ensure!(
        frame.data_base64.len() <= 3 * 1024 * 1024,
        "oversized frame"
    );
    Ok(json!({"type":"image","mimeType":frame.mime_type,"data":frame.data_base64}))
}

fn text(s: impl AsRef<str>) -> Value {
    json!({"type":"text","text":s.as_ref()})
}

struct Live {
    driver: Driver,
    pid: u32,
    foreground: bool,
    desktop_hover: bool,
    camera: Option<Camera>,
    windows: Windows,
    view: Option<View>,
    generation: u64,
    stopped: bool,
}

fn select(previous: &Windows, now: &Windows, current: Option<u64>) -> Option<u64> {
    if now.len() == 1 {
        return now.keys().next().copied();
    }
    let mut opened = now.keys().filter(|id| !previous.contains_key(id));
    match (opened.next(), opened.next()) {
        (Some(id), None) => Some(*id),
        (None, None) => current.filter(|id| now.contains_key(id)),
        _ => None,
    }
}

// An explicit desktop grant permits a *hover*, never desktop clicks.
// For this X11 path require a one-to-one image instead of guessing a scale.
fn desktop_point(view: &View, bounds: &Value, [x, y]: [u32; 2]) -> Result<(i32, i32)> {
    let (w, h) = view.pixels.context("missing action frame")?;
    ensure!(
        bounds["width"] == w && bounds["height"] == h && u64::from(x) < w && u64::from(y) < h,
        "desktop hover needs a 1:1 window frame"
    );
    let offset = |key: &str, delta: u32| {
        bounds[key]
            .as_i64()
            .and_then(|v| v.checked_add(i64::from(delta)))
            .and_then(|v| i32::try_from(v).ok())
            .context("invalid desktop bounds")
    };
    Ok((offset("x", x)?, offset("y", y)?))
}

// The typed pointer receipt reports dispatch through effect, whereas
// run_steps reports ok. Neither means the app achieved the desired result.
fn dispatched(desktop_hover: bool, data: &Value) -> bool {
    if desktop_hover {
        matches!(data["effect"].as_str(), Some("confirmed" | "unverifiable"))
    } else {
        data["ok"] == true
    }
}

impl Live {
    async fn windows(&self) -> Result<Windows> {
        let r = call(
            &self.driver,
            "list_windows",
            json!({"pid":self.pid,"on_screen_only":true}),
        )
        .await?;
        ensure!(!r.is_error, "window discovery failed: {}", r.text);
        let data = structured(&r)?;
        let mut windows = Windows::new();
        for w in data["windows"].as_array().context("invalid window list")? {
            if w["pid"] != self.pid || w["is_on_screen"] == false {
                continue;
            }
            if let Some(id) = w["window_id"].as_u64().filter(|id| *id != 0) {
                let title: String = w["title"]
                    .as_str()
                    .unwrap_or_default()
                    .chars()
                    .take(160)
                    .collect();
                windows.insert(id, json!({"title":title,"bounds":w["bounds"]}));
            }
        }
        ensure!(!windows.is_empty(), "authorized app has no visible windows");
        Ok(windows)
    }

    async fn dispatch(
        &self,
        window: u64,
        step: &Value,
        desktop: Option<(i32, i32)>,
    ) -> Result<ToolResult> {
        if let Some((x, y)) = desktop {
            let args =
                json!({"scope":"desktop","session":"live-actor","x":x,"y":y,"dwell_ms":1200});
            return call(&self.driver, "move_cursor", args).await;
        }
        let args = json!({
            "pid":self.pid,
            "window_id":window,
            "session":"live-actor",
            "delivery_mode":if self.foreground {"foreground"} else {"background"},
            "steps":[step]
        });
        call(&self.driver, "run_steps", args).await
    }

    async fn stop_camera(&mut self) {
        if let Some(camera) = self.camera.take() {
            camera.close().await;
        }
    }

    async fn stop(&mut self) {
        self.stopped = true;
        self.view = None;
        self.windows.clear();
        self.stop_camera().await;
    }

    async fn turn(&mut self, turn: Turn) -> Result<Value> {
        ensure!(!self.stopped, "session ended");
        if turn.stop {
            self.stop().await;
            return Ok(json!({"content":[text("Stopped. No actions sent. Previews discarded.")]}));
        }
        ensure!(turn.wait_ms <= 3000, "wait exceeds 3000 ms");
        let mut output = vec![];
        let mut failed = false;
        let mut now = match self.windows().await {
            Ok(windows) => windows,
            Err(err) => {
                self.stop().await;
                return Err(err);
            }
        };
        let current = self.view.as_ref().map(|v| v.window);
        let mut next = select(&self.windows, &now, current);
        if turn.actions.is_empty() {
            if let Some(id) = turn.window {
                ensure!(now.contains_key(&id), "window outside authorized app");
                next = Some(id);
            }
            if turn.wait_ms > 0 {
                if let Some(camera) = self.camera.as_mut().filter(|c| Some(c.window) == next) {
                    camera.wait_for_change(turn.wait_ms).await;
                    now = self.windows().await?;
                    next = select(&self.windows, &now, current);
                }
            }
        } else {
            let view = self.view.take().context("observe with {} before acting")?;
            let mut steps = view.compile(&turn)?;
            for step in &mut steps {
                // move_cursor without a typed target only animates the overlay.
                if let Some(hover) = step.get_mut("move_cursor") {
                    hover["target"] =
                        json!({"kind":"window","pid":self.pid,"window_id":view.window});
                }
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            if now != self.windows || self.camera.as_ref().is_none_or(|c| c.film.borrow().ended) {
                failed = true;
                output.push(text("View expired or windows changed. No actions sent."));
            } else {
                for (i, step) in steps.iter().enumerate() {
                    // Each dispatch remains exact-window. A new dialog must
                    // never inherit the rest of the previous window's plan.
                    let camera = self.camera.as_mut().context("preview stopped")?;
                    if turn.actions[i].uses_pixels() && !camera.still_current().await {
                        failed = true;
                        output.push(text(format!("Stopped before action {}: pixels changed or capture unavailable. Use the new view.",i+1)));
                        break;
                    }
                    if i > 0 || turn.actions[i].uses_pixels() {
                        now = self.windows().await?;
                    }
                    if now != self.windows
                        || Instant::now() >= deadline
                        || self.camera.as_ref().is_none_or(|c| c.film.borrow().ended)
                    {
                        failed = true;
                        output.push(text(format!(
                            "Stopped before action {}: window change or deadline.",
                            i + 1
                        )));
                        break;
                    }
                    let desktop = match &turn.actions[i] {
                        program::Action::Hover(point) if self.desktop_hover => {
                            Some(desktop_point(&view, &now[&view.window]["bounds"], *point)?)
                        }
                        _ => None,
                    };
                    let reply = self.dispatch(view.window, step, desktop).await?;
                    let ok = !reply.is_error && dispatched(desktop.is_some(), &structured(&reply)?);
                    if desktop.is_some() && ok && !reply.images.is_empty() {
                        output.push(text("Hover popup (observation only):"));
                        output.push(image(&reply)?);
                    }
                    output.push(text(format!(
                        "Action {}: {}",
                        i + 1,
                        reply.text.chars().take(1100).collect::<String>()
                    )));
                    if !ok {
                        failed = true;
                        break;
                    }
                }
                now = self.windows().await?;
                next = select(&self.windows, &now, current);
            }
        }
        self.view = None;
        self.windows = now;
        if let Some(camera) = &self.camera {
            let film = camera.film.borrow().clone();
            output.push(text(format!(
                "Live: {} samples, {} distinct consecutive frames for window {}{}.",
                film.samples,
                film.sequence,
                camera.window,
                if film.ended { " (stream ended)" } else { "" }
            )));
            if turn.replay {
                film.replay(&mut output);
            }
        }
        self.stop_camera().await;
        output.push(text(format!(
            "Windows in authorized app: {}",
            json!(self.windows)
        )));
        if let Some(id) = next {
            let r = call(
                &self.driver,
                "get_window_state",
                json!({
                    "pid":self.pid,"window_id":id,"session":"live-actor","include_screenshot":true,
                    "max_image_dimension":1024,"max_elements":120
                }),
            )
            .await?;
            ensure!(!r.is_error, "observation failed: {}", r.text);
            let data = structured(&r)?;
            let frame = image(&r)?;
            self.generation += 1;
            let pixels = if data["screenshot_frame_valid"] == true {
                data["screenshot_width"]
                    .as_u64()
                    .zip(data["screenshot_height"].as_u64())
            } else {
                None
            };
            self.view = Some(View {
                id: self.generation,
                window: id,
                snapshot: data["snapshot_id"].as_str().map(str::to_owned),
                pixels,
            });
            output.push(text(format!(
                "Current view {} · window {id}. {}\n{}",
                self.generation,
                if failed {
                    "Plan stopped. Check the result before continuing."
                } else {
                    "Check the outcome before claiming success."
                },
                r.text.chars().take(8000).collect::<String>()
            )));
            self.camera = Some(Camera::start(self.driver.clone(), self.pid, id, &frame));
            output.push(frame);
        } else {
            output.push(text(
                "Choose one listed window with {\"window\":ID} before acting.",
            ));
        }
        Ok(json!({"content":output,"isError":failed}))
    }
}

pub(super) fn run(pid: u32, foreground: bool, desktop_hover: bool) -> Result<()> {
    if desktop_hover {
        #[cfg(target_os = "linux")]
        ensure!(
            !platform_linux::wayland::is_wayland(),
            "desktop hover requires Linux X11"
        );
        #[cfg(not(target_os = "linux"))]
        bail!("desktop hover requires Linux X11");
    }
    crate::configure_startup_permission_mode(None, false, None, false, &[])?;
    let driver = crate::direct_driver()?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(session(driver, pid, foreground, desktop_hover))
}

async fn session(driver: Driver, pid: u32, foreground: bool, desktop_hover: bool) -> Result<()> {
    let mut live = Live {
        driver,
        pid,
        foreground,
        desktop_hover,
        camera: None,
        windows: Windows::new(),
        view: None,
        generation: 0,
        stopped: false,
    };
    let result = transport::serve(&mut live).await;
    live.stop().await;
    live.driver.shutdown().await?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hover_can_return_popup_evidence_without_claiming_the_effect() {
        let sent = json!({"effect":"unverifiable","route":"global_input"});
        assert!(dispatched(true, &sent));
        assert!(!dispatched(false, &sent));
        assert!(!dispatched(true, &json!({"effect":"refused"})));
        assert!(!dispatched(true, &json!({"ok":true})));
    }

    #[test]
    fn desktop_hover_needs_a_valid_one_to_one_frame_and_signed_origin() {
        let view = View {
            id: 1,
            window: 10,
            snapshot: None,
            pixels: Some((120, 80)),
        };
        let bounds = json!({"x":-130,"y":40,"width":120,"height":80});
        assert_eq!(desktop_point(&view, &bounds, [50, 40]).unwrap(), (-80, 80));
        assert_eq!(
            desktop_point(&view, &bounds, [120, 40])
                .unwrap_err()
                .to_string(),
            "desktop hover needs a 1:1 window frame"
        );
        assert_eq!(
            desktop_point(&view, &json!({"width":240,"height":160}), [50, 40])
                .unwrap_err()
                .to_string(),
            "desktop hover needs a 1:1 window frame"
        );
    }

    #[test]
    fn observe_a_unique_new_window_without_guessing_between_multiple_windows() {
        let main = Windows::from([(1, "main".into())]);
        let mut dialog = main.clone();
        dialog.insert(7, "save changes".into());
        let mut multiple = dialog.clone();
        multiple.insert(9, "another".into());
        assert_eq!(select(&main, &dialog, Some(1)), Some(7));
        assert_eq!(select(&dialog, &main, Some(7)), Some(1));
        assert_eq!(select(&main, &multiple, Some(1)), None);
        assert_eq!(select(&Windows::new(), &dialog, None), None);
        assert_eq!(select(&multiple, &dialog, Some(9)), None);
    }
}
