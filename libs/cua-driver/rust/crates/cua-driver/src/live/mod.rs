// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Feature-gated live MCP host for one explicitly authorized process.
//! All desktop operations go through the native Rust SDK and its tool checks.

mod camera;
mod context;
mod journal;
mod preview;
mod program;
mod source;
mod target;
mod transport;

use anyhow::{bail, ensure, Context, Result};
use camera::Camera;
use cua_driver_sdk::{CuaDriver, ImageContent, ToolResult};
use journal::Journal;
use program::{Turn, View};
use serde_json::{json, Value};
use source::Source;
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::time::Instant;

#[derive(Clone)]
struct Driver {
    sdk: Arc<CuaDriver>,
    target: Arc<target::Target>,
}
type Windows = BTreeMap<u64, Value>;

// A native edit receipt can precede an app's asynchronous validation,
// sheet or confirmation prompt. Share the same short reaction budget with
// drag settling. This cannot rule out a later transition.
const REACTION: Duration = Duration::from_millis(350);

async fn call(driver: &Driver, name: &str, args: Value) -> Result<ToolResult> {
    driver.target.verify()?;
    let result = driver.sdk.call_tool(name.into(), args.to_string()).await;
    // On loss of identity, discard the result. A dispatched operation has
    // an unknown receipt and must never be automatically replayed.
    driver.target.verify()?;
    Ok(result?)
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

struct Live {
    preview: preview::Publisher,
    #[cfg(all(target_os = "linux", feature = "experimental-live"))]
    private_input: Option<platform_linux::input::private_xvfb::Grant>,
    driver: Driver,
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
fn authorized_windows(data: &Value, pid: u32) -> Result<(Windows, Option<u64>)> {
    let mut windows = Windows::new();
    let mut stack = BTreeMap::new();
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
            if let Some(rank) = w["z_index"].as_i64() {
                stack.insert(rank, id);
            }
        }
    }
    ensure!(!windows.is_empty(), "authorized app has no visible windows");
    // Only offer the frontmost app window on the initial observation, and
    // only with a complete, unambiguous stack. A change of stacking during
    // a program must never retarget input or look like a new dialog.
    let front = if stack.len() == windows.len() {
        stack.last_key_value().map(|(_, id)| *id)
    } else {
        None
    };
    Ok((windows, front))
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

// A direct action receipt reports dispatch through effect, whereas
// run_steps reports ok. Neither means the app achieved the desired result.
fn dispatched(direct: bool, data: &Value) -> bool {
    if direct {
        matches!(data["effect"].as_str(), Some("confirmed" | "unverifiable"))
    } else {
        data["ok"] == true
    }
}

impl Live {
    // The Linux menu tool binds an XID and honors background delivery.
    // Other native menu routes may activate a window. Keep them out of a
    // background session even if the model constructs the action by hand.
    fn menus(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            platform_linux::desktop::desktop() == platform_linux::desktop::Desktop::X11
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.foreground
        }
    }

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
        if self.private_input.is_some() {
            notice.push_str(" Private Xvfb has a separate pointer and keyboard. Prefer set for fields and dropdowns even under cover. To navigate, click an exposed point or use tab and arrow keys. Verify the caret before using select_all and insert.");
        }
        notice
    }

    async fn windows(&self, log: &mut Journal) -> Result<Windows> {
        Ok(self.discover(log).await?.0)
    }

    async fn discover(&self, log: &mut Journal) -> Result<(Windows, Option<u64>)> {
        let r = call(
            &self.driver,
            "list_windows",
            json!({"pid":self.driver.target.pid,"on_screen_only":true}),
        )
        .await?;
        ensure!(!r.is_error, "window discovery failed: {}", r.text);
        let data = structured(&r)?;
        let (windows, front) = authorized_windows(&data, self.driver.target.pid)?;
        if !self.windows.is_empty() && self.windows != windows {
            log.windows_changed();
        }
        Ok((windows, front))
    }

    async fn dispatch(
        &self,
        window: u64,
        session: &str,
        step: &Value,
        desktop: Option<(i32, i32)>,
    ) -> Result<ToolResult> {
        if let Some((x, y)) = desktop {
            let args = json!({"scope":"desktop","session":session,"x":x,"y":y,"dwell_ms":1200});
            return call(&self.driver, "move_cursor", args).await;
        }
        let mut args = json!({
            "pid":self.driver.target.pid,
            "window_id":window,
            "session":session,
            "delivery_mode":if self.foreground {"foreground"} else {"background"}
        });
        let tool = if let Some(menu) = step.get("invoke_menu") {
            // invoke_menu is a direct SDK action, outside run_steps.
            args["path"] = menu["path"].clone();
            "invoke_menu"
        } else if let Some(tree) = step.get("live_tree") {
            args["session"] = json!("live-actor");
            for key in ["element_token", "action", "readout", "position", "name"] {
                if let Some(value) = tree.get(key) {
                    args[key] = value.clone();
                }
            }
            "live_tree"
        } else {
            args["steps"] = json!([step]);
            "run_steps"
        };
        call(&self.driver, tool, args).await
    }

    async fn stop_camera(&mut self) {
        if let Some(camera) = self.camera.take() {
            camera.close().await;
        }
    }

    async fn stop(&mut self) {
        self.stopped = true;
        #[cfg(all(target_os = "linux", feature = "experimental-live"))]
        self.private_input.take();
        self.view = None;
        self.windows.clear();
        self.stop_camera().await;
    }

    async fn turn(&mut self, turn: Turn, log: &mut Journal) {
        if let Err(error) = self.run_turn(turn, log).await {
            if self.stopped || self.driver.target.verify().is_err() {
                self.stop().await;
                log.fail(error.to_string());
                return;
            }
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
        turn.validate_observation()?;
        let (mut now, front) = match self.discover(log).await {
            Ok(windows) => windows,
            Err(err) => {
                self.stop().await;
                return Err(err);
            }
        };
        let current = self.view.as_ref().map(|v| v.window);
        let selected = if turn.actions.is_empty() {
            if let Some(id) = turn.window {
                ensure!(now.contains_key(&id), "window outside authorized app");
            }
            if self.windows.is_empty() && turn.window.is_none() && now.len() > 1 && front.is_some()
            {
                log.push("Showing the frontmost window of this app. Inspect dialogs before editing. Use window to switch.");
                front
            } else {
                turn.window
            }
        } else {
            let view = self.view.take().context("observe with {} before acting")?;
            match view.compile(&turn, self.menus()) {
                // A bad program consumes the view but doesn't end observation.
                // Never honor a window selector smuggled into an action turn.
                Err(err) => log.fail(err.to_string()),
                Ok(_) if now != self.windows => {
                    let opened = now
                        .keys()
                        .filter(|id| !self.windows.contains_key(id))
                        .count();
                    let closed = self
                        .windows
                        .keys()
                        .filter(|id| !now.contains_key(id))
                        .count();
                    log.fail(format!(
                        "Windows changed before input ({opened} opened, {closed} closed)."
                    ));
                }
                Ok(_) if self.camera.as_ref().is_none_or(Camera::ended) => {
                    log.fail("View expired before input.");
                }
                Ok(steps) => {
                    self.run_plan(&view, &turn.actions, steps, log).await?;
                    if !log.failed && matches!(turn.actions.last(), Some(program::Action::Drag(_)))
                    {
                        if let Some(camera) = &mut self.camera {
                            camera.settle().await;
                        }
                    }
                    now = self.windows(log).await?;
                }
            }
            None
        };
        let mut next = selected.or_else(|| select(&self.windows, &now, current));
        let ms = match (turn.wait_for, turn.wait_ms) {
            (Some(_), 0) => 1500,
            (_, n) => n,
        };
        if !log.failed && ms != 0 && self.windows == now && next == current && current.is_some() {
            now = self
                .wait(
                    turn.wait_for.unwrap_or_default(),
                    Instant::now() + Duration::from_millis(ms),
                    log,
                )
                .await?;
            next = select(&self.windows, &now, current);
        }
        self.view = None;
        self.windows = now;
        if let Some(camera) = &mut self.camera {
            camera.report(log, turn.replay);
            if Some(camera.window) != next || camera.ended() {
                self.stop_camera().await;
            }
        }
        // AX and capture can straddle a dialog appearing. Reconcile once
        // before issuing a new view, never replay the preceding actions.
        let mut observation = None;
        let mut source = None;
        for _ in 0..2 {
            let Some(id) = next else { break };
            if self.camera.is_none() && source.is_none() {
                let prepared =
                    Source::prepare(&self.driver, id, !self.foreground && !self.desktop_hover)
                        .await?;
                if prepared.started_stream() {
                    // Stream startup can be much slower than a snapshot.
                    // Re-establish the observation baseline while the stream
                    // is active. Input still requires a later, separate call.
                    let active = self.windows(log).await?;
                    next = select(&self.windows, &active, Some(id));
                    self.windows = active;
                    if next != Some(id) {
                        continue;
                    }
                }
                source = Some(prepared);
            }
            let result = call(
                &self.driver,
                "get_window_state",
                turn.observation(self.driver.target.pid, id),
            )
            .await?;
            let after = self.windows(log).await?;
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
            if next != Some(id) || !source.as_ref().is_some_and(Source::started_stream) {
                source = None;
                self.stop_camera().await;
            }
        }
        let mut listed = self.windows.clone();
        for w in listed.values_mut() {
            let title = w["title"].as_str().unwrap_or_default();
            w["title"] = json!(title.chars().take(160).collect::<String>());
        }
        log.push(format!("Windows in authorized app: {}", json!(listed)));
        if let Some((id, result, source)) = observation {
            self.observe(id, result, source, turn.image_only, log)
                .await?;
        } else if next.is_some() {
            log.fail("Windows are still changing. Observe again before continuing.");
        } else {
            log.push("Choose one listed window with {\"window\":ID} before acting.");
        }
        Ok(())
    }

    async fn wait(
        &mut self,
        until: program::WaitFor,
        end: Instant,
        log: &mut Journal,
    ) -> Result<Windows> {
        // A new modal need not damage its parent. Check the authorized
        // window list while waiting without walking the AX tree.
        loop {
            let Some(camera) = &mut self.camera else {
                return self.windows(log).await;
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
            let now = self.windows(log).await?;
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
        let mut watch_until = Instant::now();
        let deadline = watch_until + Duration::from_secs(10);
        #[cfg(all(target_os = "linux", feature = "experimental-live"))]
        let keys = platform_linux::input::focus_guard::live::KeyRun::default();
        for (i, (action, mut step)) in actions.iter().zip(steps).enumerate() {
            // A dialog must never inherit the rest of its parent's plan.
            let n = i + 1;
            // Let consecutive field edits run together. Before an activation,
            // watch for a delayed dialog for the balance of the last edit's
            // budget. Always revalidate coordinates *after* this wait.
            if action.activates()
                && Instant::now() < watch_until
                && (self.windows(log).await? != self.windows
                    || self
                        .wait(program::WaitFor::Window, watch_until, log)
                        .await?
                        != self.windows)
            {
                log.fail(format!(
                    "Stopped before action {n}: window changed after editing."
                ));
                break;
            }
            if action.uses_pixels() {
                let camera = self.camera.as_mut().context("preview stopped")?;
                if let Err(reason) = camera.verify_pixels().await {
                    log.fail(format!("Stopped before action {n}: {reason}. Use the new view. Prefer a control name or row if available."));
                    break;
                }
            }
            let refusal =
                if (i > 0 || action.uses_pixels()) && self.windows(log).await? != self.windows {
                    Some("window changed")
                } else if Instant::now() >= deadline {
                    Some("10-second plan deadline reached")
                } else if self.camera.as_ref().is_none_or(Camera::ended) {
                    Some("window stream ended")
                } else {
                    None
                };
            if let Some(reason) = refusal {
                log.fail(format!("Stopped before action {n}: {reason}."));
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
                    step["move_cursor"]["target"] = json!({"kind":"window","pid":self.driver.target.pid,"window_id":view.window});
                    None
                }
                _ => None,
            };
            let started = Instant::now();
            let reply = {
                #[cfg(all(target_os = "linux", feature = "experimental-live"))]
                let _target = platform_linux::input::focus_guard::live::for_window(
                    self.driver.target.pid,
                    view.window,
                    action.observed_by_host(n == actions.len()),
                    (self.private_input.is_some() && action.typing())
                        .then(|| (&keys, actions.get(n).is_some_and(program::Action::typing))),
                )?;
                log.begin(action);
                self.dispatch(view.window, action.session(), &step, desktop)
                    .await?
            };
            let data = if reply.is_error {
                structured(&reply).unwrap_or_default()
            } else {
                structured(&reply)?
            };
            let direct = desktop.is_some()
                || step.get("live_tree").is_some()
                || matches!(action, program::Action::Menu(_));
            let ok = !reply.is_error && dispatched(direct, &data);
            if !ok
                && (reply.error_code.as_deref() == Some("background_unavailable")
                    || data["steps"][0]["code"] == "background_unavailable")
            {
                // The SDK can recommend explicit foreground escalation. A
                // live actor has no authority to change the host's grant.
                #[cfg(all(target_os = "linux", feature = "experimental-live"))]
                if self.private_input.is_some() {
                    log.push(format!("Action {n}: background_unavailable for this route. Try set for a field, a single left click at an exposed point, or use tab and arrow keys within the app. Check focus before inserting text."));
                    log.receipt(false);
                    break;
                }
                let alternative = if self.menus() {
                    " or an exact native menu path"
                } else {
                    ""
                };
                log.push(format!("Action {n}: background_unavailable. This input cannot run in the background. Try a named control{alternative}. Only the host can grant foreground input."));
            } else {
                let receipt = reply
                    .text
                    .strip_prefix("run_steps: 1/1 steps ok\n1. ")
                    .unwrap_or(&reply.text);
                log.push(format!(
                    "Action {n}: {}",
                    receipt.chars().take(1100).collect::<String>()
                ));
            }
            log.receipt(ok);
            if !ok {
                break;
            }
            if action.edits() {
                watch_until = (Instant::now() + REACTION).min(deadline);
            }
            if action.is_text_block() {
                // A spreadsheet can still be processing queued keys after
                // type_text returns. Do not blindly advance past that edit.
                let camera = self.camera.as_mut().context("preview stopped")?;
                let until = (Instant::now() + Duration::from_millis(1500)).min(deadline);
                if camera.response_since(started, until).await {
                    camera.settle().await;
                } else {
                    let pending = format!("Action {n}: text was sent but no new visual response was seen. It may still arrive. Observe with wait_for:change before repeating input.");
                    if n < actions.len() {
                        log.fail(pending);
                        break;
                    }
                    log.push(pending);
                }
            }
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
        image_only: bool,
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
            // Some SDKs preserve an earlier snapshot on a capture-only
            // read. It cannot supply rows for an image-only live view.
            snapshot: if image_only {
                None
            } else {
                data["snapshot_id"].as_str().map(str::to_owned)
            },
            pixels,
            sheet: None,
        });
        let (tree, partial) = if image_only {
            (
                "Image only. Observe with {} for numbered controls.".to_owned(),
                false,
            )
        } else {
            let raw = data["tree_markdown"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&r.text);
            let (text, truncated) = context::compact(raw, &data["elements"]);
            (
                text,
                truncated || data["degraded"] == true || data["truncated"] == true,
            )
        };
        log.push(format!(
            "Current view {} · window {id}. {}\n{}",
            self.generation,
            if log.failed {
                "Plan stopped. Check the result before continuing."
            } else {
                "Check the outcome before claiming success."
            },
            tree
        ));
        if partial {
            log.push("Partial accessibility context. Missing controls may still be present. Use query to focus on specific text.");
        }
        if cfg!(target_os = "linux")
            && self.menus()
            && data["elements"].as_array().into_iter().flatten().any(|el| {
                el["role"] == "table cell"
                    && el["actions"]
                        .as_array()
                        .is_some_and(|a| a.iter().any(|name| name == "expand or contract"))
            })
        {
            log.push(r#"Tree rows support {"tree":{"row":3,"action":"expand"}}. Use the numbered cell with the group name. Read the new rows, then use action "open" on a leaf. This also works behind other windows."#);
        }
        if pixels.is_none() {
            log.push("Image for observation only. Coordinate input unavailable.");
        }
        if let Some(camera) = &mut self.camera {
            camera.renew(&frame);
        } else {
            let camera = Camera::start(
                self.driver.clone(),
                id,
                &frame,
                source.context("missing prepared source")?,
                self.preview.clone(),
            );
            log.push(format!(
                "Watching via {}. {} Use only the current image for input.",
                camera.backend,
                self.delivery_notice()
            ));
            self.camera = Some(camera);
        }
        #[cfg(all(target_os = "linux", feature = "experimental-live"))]
        if let (Some(_), Some(size)) = (&self.private_input, pixels) {
            if tree
                .lines()
                .any(|line| line.trim_start().starts_with("- document spreadsheet = "))
            {
                if let Some(sheet) = program::Sheet::from_elements(&data["elements"]) {
                    log.push(format!(
                        r#"Spreadsheet. Current cell {}. Use {{"click":"B2"}} even under cover. Driver checks the address. Use insert to replace, then Enter to commit (up to 4 such edits per call). Avoid the address box and Backspace, which can activate the app or open dialogs. Switch sheets with the numbered tab in a separate call."#,
                        sheet.address
                    ));
                    self.view.as_mut().context("no current view")?.sheet = Some(sheet);
                } else {
                    log.push("Spreadsheet. Use an exposed cell or arrow keys and check the address before inserting. Avoid the name box and Backspace, which can activate the app or open dialogs.");
                }
            }
            let pid = self.driver.target.pid;
            if let Ok(Ok(rects)) = tokio::task::spawn_blocking(move || {
                platform_linux::input::private_xvfb::drag_obstructions(pid, id, size)
            })
            .await
            {
                if !rects.is_empty() {
                    log.push(format!(
                        "Drag paths must avoid covered areas [left,top,right,bottom]: {}. Use uncovered points for clicks that set the caret. Named controls can work under cover.",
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
    let target = Arc::new(target::Target::bind(pid)?);
    crate::configure_startup_permission_mode(None, false, None, false, &[])?;
    #[cfg(all(target_os = "linux", feature = "experimental-live"))]
    platform_linux::input::focus_guard::live::dedicate_to(pid)?;
    let driver = Driver {
        sdk: crate::direct_driver()?,
        target,
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(session(driver, foreground, desktop_hover, private_xvfb))
}

async fn session(
    driver: Driver,
    foreground: bool,
    desktop_hover: bool,
    _private_xvfb: bool,
) -> Result<()> {
    let (preview, viewer) = preview::channel();
    let mut live = Live {
        preview,
        #[cfg(all(target_os = "linux", feature = "experimental-live"))]
        private_input: _private_xvfb
            .then(|| platform_linux::input::private_xvfb::authorize(driver.target.pid))
            .transpose()?,
        driver,
        foreground,
        desktop_hover,
        camera: None,
        windows: Windows::new(),
        view: None,
        generation: 0,
        stopped: false,
    };
    let result = transport::serve(&mut live, viewer).await;
    live.driver.sdk.shutdown().await?;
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
            sheet: None,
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
                .0
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            [1]
        );
    }

    #[test]
    fn only_a_complete_stack_can_choose_a_starting_window() {
        let mut data = json!({"windows":[
            {"pid":5,"window_id":2,"z_index":7},
            {"pid":6,"window_id":3,"z_index":11},
            {"pid":5,"window_id":4,"z_index":3},
            {"pid":5,"window_id":7,"z_index":12,"kind":"window_sharing_indicator"}
        ]});
        let (original, front) = authorized_windows(&data, 5).unwrap();
        assert_eq!(front, Some(2));
        for (rank, expected) in [(json!(null), None), (json!(7), None), (json!(8), Some(4))] {
            data["windows"][2]["z_index"] = rank;
            let (now, top) = authorized_windows(&data, 5).unwrap();
            assert_eq!(top, expected);
            assert_eq!(original, now);
            assert_eq!(select(&original, &now, Some(2)), Some(2));
        }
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
