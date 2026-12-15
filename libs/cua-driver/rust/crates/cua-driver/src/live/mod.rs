// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Feature-gated live MCP host for one explicitly authorized process.
//! All desktop operations go through the native Rust SDK and its tool checks.

mod camera;
mod preview;
mod program;
mod source;
mod transport;

use anyhow::{bail, ensure, Context, Result};
use camera::Camera;
use cua_driver_sdk::{CuaDriver, ImageContent, ToolResult};
use program::{Turn, View};
use serde_json::{json, Value};
use source::Source;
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

fn image(images: &[ImageContent]) -> Result<Value> {
    let [frame] = images else {
        bail!("no unique frame")
    };
    ensure!(
        frame.data_base64.len() <= 3 * 1024 * 1024,
        "oversized frame"
    );
    Ok(json!({"type":"image","mimeType":frame.mime_type,"data":frame.data_base64}))
}

fn window_image(images: &[ImageContent], data: &Value) -> Result<Value> {
    ensure!(
        data["screenshot_composited"] != true,
        "a window-only capture is unavailable"
    );
    image(images)
}

fn text(s: impl AsRef<str>) -> Value {
    json!({"type":"text","text":s.as_ref()})
}

/// Keep receipts even if window discovery, capture or another SDK call
/// fails after a mutation. A completed step is never proof of app success.
struct Journal {
    content: Vec<Value>,
    requested: usize,
    progress: Option<tokio::sync::mpsc::Sender<(usize, bool)>>,
    attempted: usize,
    answered: usize,
    completed: usize,
    failed: bool,
}

impl Journal {
    fn new(requested: usize) -> Self {
        Self {
            requested,
            progress: None,
            content: vec![],
            attempted: 0,
            answered: 0,
            completed: 0,
            failed: false,
        }
    }

    fn push(&mut self, message: impl AsRef<str>) {
        self.content.push(text(message));
    }

    fn fail(&mut self, message: impl AsRef<str>) {
        self.failed = true;
        self.push(message);
    }

    fn finish(mut self, view: Option<&View>, camera: Option<&Camera>) -> Value {
        let unattempted = self.requested - self.attempted;
        if self.failed && self.requested > 0 {
            let status = if self.answered < self.attempted {
                "Last dispatch has no reliable receipt and may have run."
            } else if self.completed < self.attempted {
                "Check the failed step's receipt before retrying."
            } else if self.completed == 0 {
                "No actions sent."
            } else {
                "Check earlier effects before retrying."
            };
            self.content.insert(
                0,
                text(format!(
                    "{} of {} steps returned OK, {} unattempted. {status}",
                    self.completed, self.requested, unattempted
                )),
            );
        }
        // Some clients replace all text blocks with structuredContent.
        // Keep the receipts, control indices and image labels together in
        // content and expose machine-readable counters as client metadata.
        json!({"content":self.content,"isError":self.failed,
            "_meta":{"ai.cua/live":{
                "view":view.map(|v| v.id), "window":view.map(|v|v.window),
                "source":camera.map(|c|c.backend),
                "requested":self.requested, "attempted":self.attempted, "completed":self.completed,
                "unattempted":unattempted, "missing_receipt": self.answered < self.attempted
            }}
        })
    }
}

struct Live {
    preview: preview::Publisher,
    #[cfg(all(target_os = "linux", feature = "experimental-live"))]
    private_pointer: Option<platform_linux::input::private_xvfb::Grant>,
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

// macOS can attribute the system sharing indicator to the captured app.
// It is not an app window and must never become a dialog or input target.
fn authorized_windows(data: &Value, pid: u32) -> Result<Windows> {
    let mut windows = Windows::new();
    for w in data["windows"].as_array().context("invalid window list")? {
        if w["pid"] != pid
            || w["is_on_screen"] == false
            || w["kind"] == cua_driver_contract::WINDOW_KIND_SHARING_INDICATOR
        {
            continue;
        }
        if let Some(id) = w["window_id"].as_u64().filter(|id| *id != 0) {
            let title = w["title"].as_str().unwrap_or_default();
            windows.insert(id, json!({"title":title,"bounds":w["bounds"]}));
        }
    }
    ensure!(!windows.is_empty(), "authorized app has no visible windows");
    Ok(windows)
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
    fn delivery_notice(&self) -> String {
        let mut notice = String::from(if self.foreground {
            "Foreground delivery can change focus and move the pointer."
        } else {
            "Background delivery targets this app without switching to foreground input. Named controls can work behind other windows. The app can still open dialogs."
        });
        if self.desktop_hover {
            notice.push_str(" Hover moves the desktop pointer and may show other apps.");
        }
        #[cfg(all(target_os = "linux", feature = "experimental-live"))]
        if self.private_pointer.is_some() {
            notice.push_str(" Drags use a separate pointer on this private display.");
        }
        notice
    }

    async fn windows(&self) -> Result<Windows> {
        let r = call(
            &self.driver,
            "list_windows",
            json!({"pid":self.pid,"on_screen_only":true}),
        )
        .await?;
        ensure!(!r.is_error, "window discovery failed: {}", r.text);
        let data = structured(&r)?;
        authorized_windows(&data, self.pid)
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
        #[cfg(all(target_os = "linux", feature = "experimental-live"))]
        let _target = platform_linux::input::focus_guard::live::for_window(self.pid, window)?;
        call(&self.driver, "run_steps", args).await
    }

    async fn stop_camera(&mut self) {
        if let Some(camera) = self.camera.take() {
            camera.close().await;
        }
    }

    async fn stop(&mut self) {
        self.stopped = true;
        #[cfg(all(target_os = "linux", feature = "experimental-live"))]
        self.private_pointer.take();
        self.view = None;
        self.windows.clear();
        self.stop_camera().await;
    }

    async fn turn(&mut self, turn: Turn, log: &mut Journal) {
        if let Err(error) = self.run_turn(turn, log).await {
            self.view = None;
            self.stop_camera().await;
            log.fail(format!(
                "{error}. Observe again before deciding whether to retry."
            ));
        }
    }

    async fn run_turn(&mut self, turn: Turn, log: &mut Journal) -> Result<()> {
        ensure!(!self.stopped, "session ended");
        if turn.stop {
            self.stop().await;
            log.push("Stopped. No actions sent. Previews discarded.");
            return Ok(());
        }
        ensure!(turn.wait_ms <= 3000, "wait exceeds 3000 ms");
        let mut now = match self.windows().await {
            Ok(windows) => windows,
            Err(err) => {
                self.stop().await;
                return Err(err);
            }
        };
        let current = self.view.as_ref().map(|v| v.window);
        if turn.actions.is_empty() {
            if let Some(id) = turn.window {
                ensure!(now.contains_key(&id), "window outside authorized app");
            }
        } else {
            let view = self.view.take().context("observe with {} before acting")?;
            let steps = view.compile(&turn)?;
            if now != self.windows || self.camera.as_ref().is_none_or(Camera::ended) {
                log.fail("View expired or windows changed. No actions sent.");
            } else {
                self.run_plan(&view, &turn.actions, steps, log).await?;
                if !log.failed && matches!(turn.actions.last(), Some(program::Action::Drag(_))) {
                    if let Some(camera) = &mut self.camera {
                        camera.settle().await;
                    }
                }
                now = self.windows().await?;
            }
        }
        let mut next = turn.window.or_else(|| select(&self.windows, &now, current));
        let ms = match (turn.wait_for, turn.wait_ms) {
            (Some(_), 0) => 1500,
            (_, n) => n,
        };
        if !log.failed && ms != 0 && self.windows == now && next == current && current.is_some() {
            now = self.wait(turn.wait_for.unwrap_or_default(), ms).await?;
            next = select(&self.windows, &now, current);
        }
        self.view = None;
        self.windows = now;
        if let Some(camera) = &self.camera {
            camera.report(&mut log.content, turn.replay);
            if Some(camera.window) != next || camera.ended() {
                self.stop_camera().await;
            }
        }
        // AX and capture can straddle a dialog appearing. Reconcile once
        // before issuing a new view, never replay the preceding actions.
        let mut observation = None;
        for _ in 0..2 {
            let Some(id) = next else { break };
            let source = if self.camera.is_none() {
                Some(Source::prepare(self.pid, id, !self.foreground && !self.desktop_hover).await?)
            } else {
                None
            };
            let result = call(
                &self.driver,
                "get_window_state",
                json!({
                    "pid":self.pid,"window_id":id,"session":"live-actor","include_screenshot":true,
                    "max_image_dimension":1024,"max_elements":120
                }),
            )
            .await?;
            let after = self.windows().await?;
            if after == self.windows {
                ensure!(!result.is_error, "observation failed: {}", result.text);
                ensure!(
                    !self.camera.as_ref().is_some_and(Camera::ended),
                    "window stream ended during capture"
                );
                observation = Some((id, result, source));
                break;
            }
            next = select(&self.windows, &after, Some(id));
            self.windows = after;
            self.stop_camera().await;
        }
        let mut listed = self.windows.clone();
        for w in listed.values_mut() {
            let title = w["title"].as_str().unwrap_or_default();
            w["title"] = json!(title.chars().take(160).collect::<String>());
        }
        log.push(format!("Windows in authorized app: {}", json!(listed)));
        if let Some((id, result, source)) = observation {
            self.observe(id, result, source, log).await?;
        } else if next.is_some() {
            log.fail("Windows are still changing. Observe again before continuing.");
        } else {
            log.push("Choose one listed window with {\"window\":ID} before acting.");
        }
        Ok(())
    }

    async fn wait(&mut self, until: program::WaitFor, ms: u64) -> Result<Windows> {
        let end = Instant::now() + Duration::from_millis(ms);
        // A new modal need not damage its parent. Check the authorized
        // window list during an explicit wait without walking the AX tree.
        loop {
            let Some(camera) = &mut self.camera else {
                return self.windows().await;
            };
            let slice = end
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(120));
            let changed = match until {
                program::WaitFor::Change => camera.wait_for_change(slice).await,
                program::WaitFor::Window => {
                    tokio::time::sleep(slice).await;
                    camera.ended()
                }
            };
            let now = self.windows().await?;
            if changed || now != self.windows || Instant::now() >= end {
                return Ok(now);
            }
        }
    }

    async fn run_plan(
        &mut self,
        view: &View,
        actions: &[program::Action],
        steps: Vec<Value>,
        log: &mut Journal,
    ) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        for (i, (action, mut step)) in actions.iter().zip(steps).enumerate() {
            // A dialog must never inherit the rest of its parent's plan.
            let n = i + 1;
            if action.uses_pixels() {
                let camera = self.camera.as_mut().context("preview stopped")?;
                if !camera.still_current().await {
                    log.fail(format!("Stopped before action {n}: pixels changed or capture unavailable. Use the new view."));
                    break;
                }
            }
            if ((i > 0 || action.uses_pixels()) && self.windows().await? != self.windows)
                || Instant::now() >= deadline
                || self.camera.as_ref().is_none_or(Camera::ended)
            {
                log.fail(format!(
                    "Stopped before action {n}: window change or deadline."
                ));
                break;
            }
            let desktop = match action {
                program::Action::Hover(point) if self.desktop_hover => Some(desktop_point(
                    view,
                    &self.windows[&view.window]["bounds"],
                    *point,
                )?),
                program::Action::Hover(_) => {
                    // Without a typed target move_cursor only animates the overlay.
                    step["move_cursor"]["target"] =
                        json!({"kind":"window","pid":self.pid,"window_id":view.window});
                    None
                }
                _ => None,
            };
            log.attempted = n;
            let reply = self.dispatch(view.window, &step, desktop).await?;
            log.push(format!(
                "Action {n}: {}",
                reply.text.chars().take(1100).collect::<String>()
            ));
            let ok = !reply.is_error && dispatched(desktop.is_some(), &structured(&reply)?);
            log.answered = n;
            if let Some(tx) = &log.progress {
                let _ = tx.try_send((n, ok));
            }
            if !ok {
                log.failed = true;
                break;
            }
            log.completed = n;
            if desktop.is_some() && !reply.images.is_empty() {
                log.push("Hover popup (observation only):");
                log.content.push(image(&reply.images)?);
            }
        }
        Ok(())
    }

    async fn observe(
        &mut self,
        id: u64,
        r: ToolResult,
        source: Option<Source>,
        log: &mut Journal,
    ) -> Result<()> {
        let data = structured(&r)?;
        let frame = window_image(&r.images, &data)?;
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
        let tree = data["tree_markdown"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&r.text);
        log.push(format!(
            "Current view {} · window {id}. {}\n{}",
            self.generation,
            if log.failed {
                "Plan stopped. Check the result before continuing."
            } else {
                "Check the outcome before claiming success."
            },
            tree.chars().take(8000).collect::<String>()
        ));
        if data["degraded"] == true || data["truncated"] == true || tree.chars().nth(8000).is_some()
        {
            log.push("Partial accessibility context. Missing controls may still be present.");
        }
        if pixels.is_none() {
            log.push("Image for observation only. Coordinate input unavailable.");
        }
        if let Some(camera) = &mut self.camera {
            camera.renew(&frame);
        } else {
            let camera = Camera::start(
                self.driver.clone(),
                self.pid,
                id,
                &frame,
                source.context("missing prepared source")?,
                self.preview.clone(),
            )
            .await;
            log.push(format!(
                "Watching via {}. {} Use only the current image for input.",
                camera.backend,
                self.delivery_notice()
            ));
            self.camera = Some(camera);
        }
        #[cfg(all(target_os = "linux", feature = "experimental-live"))]
        if let (Some(_), Some(size)) = (&self.private_pointer, pixels) {
            let pid = self.pid;
            if let Ok(Ok(rects)) = tokio::task::spawn_blocking(move || {
                platform_linux::input::private_xvfb::drag_obstructions(pid, id, size)
            })
            .await
            {
                if !rects.is_empty() {
                    log.push(format!(
                        "Drag paths must avoid covered areas [left,top,right,bottom]: {}. This restriction applies to drags only. Use uncovered parts of both items.",
                        json!(rects)
                    ));
                }
            }
        }
        log.content.push(frame);
        Ok(())
    }
}

pub(super) fn run(
    pid: u32,
    foreground: bool,
    desktop_hover: bool,
    private_xvfb: bool,
) -> Result<()> {
    #[cfg(not(all(target_os = "linux", feature = "experimental-live")))]
    ensure!(!private_xvfb, "private pointer requires Linux Xvfb");
    if desktop_hover {
        #[cfg(target_os = "linux")]
        ensure!(
            platform_linux::desktop::desktop() == platform_linux::desktop::Desktop::X11,
            "desktop hover requires Linux X11"
        );
        #[cfg(not(target_os = "linux"))]
        bail!("desktop hover requires Linux X11");
    }
    crate::configure_startup_permission_mode(None, false, None, false, &[])?;
    #[cfg(all(target_os = "linux", feature = "experimental-live"))]
    platform_linux::input::focus_guard::live::dedicate_to(pid)?;
    let driver = crate::direct_driver()?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(session(
        driver,
        pid,
        foreground,
        desktop_hover,
        private_xvfb,
    ))
}

async fn session(
    driver: Driver,
    pid: u32,
    foreground: bool,
    desktop_hover: bool,
    _private_xvfb: bool,
) -> Result<()> {
    let (preview, viewer) = preview::channel();
    let mut live = Live {
        preview,
        #[cfg(all(target_os = "linux", feature = "experimental-live"))]
        private_pointer: _private_xvfb
            .then(|| platform_linux::input::private_xvfb::authorize(pid))
            .transpose()?,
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
    let result = transport::serve(&mut live, viewer).await;
    live.driver.shutdown().await?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_region_fallback_cannot_become_a_window_frame() {
        let shot = [ImageContent {
            mime_type: "image/png".into(),
            data_base64: "eA==".into(),
        }];
        assert_eq!(
            window_image(&shot, &json!({"screenshot_composited":true}))
                .unwrap_err()
                .to_string(),
            "a window-only capture is unavailable"
        );
        assert_eq!(window_image(&shot, &json!({})).unwrap()["data"], "eA==");
    }

    #[test]
    fn failure_after_dispatch_keeps_receipts_and_separates_unknown_from_unsent() {
        let mut journal = Journal::new(4);
        journal.push("Action 1: recorded");
        journal.completed = 1;
        journal.answered = 1;
        journal.attempted = 2;
        journal.fail("connection closed");
        let reply = journal.finish(None, None);
        assert_eq!(reply["isError"], true);
        assert_eq!(reply["content"][1]["text"], "Action 1: recorded");
        assert_eq!(reply["content"][2]["text"], "connection closed");
        assert_eq!(
            reply["_meta"]["ai.cua/live"],
            json!({
                "requested":4, "attempted":2, "completed":1, "unattempted":2,
                "missing_receipt":true, "view":null, "window":null, "source":null
            })
        );
        assert!(reply.get("structuredContent").is_none());
    }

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
    fn a_sharing_indicator_cannot_become_the_next_view() {
        let mut data = json!({"windows":[
            {"pid":5,"window_id":2,"kind":"window_sharing_indicator"},
            {"pid":5,"window_id":3,"is_on_screen":false},
            {"pid":6,"window_id":4}
        ]});
        assert_eq!(
            authorized_windows(&data, 5).unwrap_err().to_string(),
            "authorized app has no visible windows"
        );
        data["windows"]
            .as_array_mut()
            .unwrap()
            .push(json!({"pid":5,"window_id":1,"title":"Document"}));
        assert_eq!(
            authorized_windows(&data, 5)
                .unwrap()
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            [1]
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
