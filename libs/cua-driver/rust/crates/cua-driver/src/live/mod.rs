// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Live layer of `cua-driver mcp --live` for one explicitly authorized
//! process. All desktop operations go through the native Rust SDK and its tool
//! checks. `models/live_session.tla` checks the session states and the checks
//! before each input.

mod camera;
mod context;
mod journal;
mod preview;
mod program;
mod source;
mod target;
mod transport;

use anyhow::{bail, ensure, Context, Result};
use camera::{Camera, FrameCheck};
use cua_driver_sdk::{CuaDriver, ImageContent, ToolResult};
use journal::Journal;
use program::{Turn, View};
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::time::Instant;

/// The process and delivery the host granted with `--live --pid`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grant {
    pub pid: u32,
    pub foreground: bool,
}

#[derive(Clone)]
struct Driver {
    sdk: Arc<CuaDriver>,
    target: Arc<target::Target>,
    foreground: bool,
}
type Windows = BTreeMap<u64, Value>;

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

fn check_surface(window: u64, data: &Value, foreground: bool) -> Result<()> {
    // A parent explicitly selected behind a modal must not yield an
    // actionable view, even when the dialog does not overlap its pixels.
    let blocked_owner = data["window_enabled"] == false
        && data["owned_windows"]
            .as_array()
            .is_some_and(|w| !w.is_empty());
    ensure!(
        !blocked_owner
            && !data["dialogs"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|dialog| dialog["modal"] == true && dialog["transient_for"] == window),
        "a modal dialog blocks this window"
    );
    // A screen crop can show the app's popups, but also unrelated pixels
    // over the window. Only the host can authorize that for a session.
    ensure!(
        foreground || data["screenshot_composited"] != true,
        "a window-only capture is unavailable"
    );
    Ok(())
}

fn empty_tree_timeout(data: &Value) -> bool {
    data["truncated"] == true
        && data["truncation_reason"] == "timeout"
        && data["element_count"] == 0
}

// The first Windows UIA call can still be loading COM or connecting to
// the provider when the ordinary walk expires. On the single read-only
// retry, use the SDK's suggested timeout. Never override a saved budget.
fn retry_walk_timeout(data: &Value, saved: Option<usize>) -> Option<u64> {
    (cfg!(target_os = "windows")
        && saved.is_none()
        && data["timeout_ms"] == cua_driver_core::tool_schema::TIMEOUT_MS_DEFAULT
        && empty_tree_timeout(data))
    .then_some(5_000)
}

// A cold provider can time out before returning even its first control.
// Spend the existing reconciliation attempt on that gap or a failed frame,
// never on a partial list, a valid empty tree or an ambiguous image.
fn transient_gap(images: &[ImageContent], data: &Value) -> bool {
    match images {
        [] => data["screenshot_error"].is_string(),
        [image] if image.data_base64.len() <= MAX_FRAME_BYTES => empty_tree_timeout(data),
        _ => false,
    }
}

const MAX_FRAME_BYTES: usize = 3 * 1024 * 1024;

fn window_image(
    window: u64,
    images: &[ImageContent],
    data: &Value,
    foreground: bool,
) -> Result<Value> {
    check_surface(window, data, foreground)?;
    let [frame] = images else {
        bail!("no unique frame")
    };
    ensure!(
        frame.data_base64.len() <= MAX_FRAME_BYTES,
        "oversized frame"
    );
    Ok(json!({"type":"image","mimeType":frame.mime_type,"data":frame.data_base64}))
}

fn text(s: impl AsRef<str>) -> Value {
    json!({"type":"text","text":s.as_ref()})
}

/// One explicit session state. A view and the watch on its window exist
/// together, and only while Ready. A turn holds both while Executing and
/// consumes the view, whatever it asks for.
enum State {
    Idle,
    Ready(Box<(View, Camera)>),
    Executing,
    Stopped,
}

struct Live {
    preview: preview::Publisher,
    driver: Driver,
    // The authorized windows when the last turn ended.
    windows: Windows,
    views: u64,
    state: State,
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

// Titles are presentation metadata. Only the selected window supplies
// coordinates, but any newly visible or missing ID can indicate a dialog.
fn stable(previous: &Windows, now: &Windows, target: u64) -> bool {
    previous.keys().eq(now.keys())
        && matches!((previous.get(&target), now.get(&target)),
            (Some(a), Some(b)) if a["bounds"] == b["bounds"])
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

#[cfg(target_os = "macos")]
fn help_tag(data: &Value, pid: u32, parent: u64, bounds: &Value) -> bool {
    data["pid"] == pid
        && data["window_id"] == parent
        && data["degraded"] != true
        && data["elements"].as_array().is_some_and(|elements| {
            elements.iter().any(|element| {
                element["role"] == "AXHelpTag"
                    && [("x", "x"), ("y", "y"), ("w", "width"), ("h", "height")]
                        .iter()
                        .all(|(key, dim)| {
                            let value = element["frame"][key].as_f64();
                            value.is_some() && value == bounds[dim].as_f64()
                        })
            })
        })
}

async fn startup_windows(
    previous: &Windows,
    mut discover: impl AsyncFnMut() -> Result<Windows>,
) -> Result<Windows> {
    let mut active = discover().await?;
    for delay in [20, 40, 80, 160] {
        if active.keys().all(|id| previous.contains_key(id)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(delay)).await;
        active = discover().await?;
    }
    Ok(active)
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

// SDK recovery advice can refer to arguments the live actor cannot send.
// Translate only typed failures, never provider text or app content.
fn failure_hint(code: Option<&str>, step: &Value) -> Option<&'static str> {
    if code == Some("background_unavailable") || step["code"] == "background_unavailable" {
        Some("background_unavailable. Only the host can grant foreground input.")
    } else if step["phase"] == "find" && step["code"] == "ambiguous" {
        Some("Ambiguous name. No input sent for this action. Choose a numbered row from the new view or use a more exact name.")
    } else {
        None
    }
}

fn live_step(mut step: Value, pacing: Option<&str>) -> Value {
    use cua_driver_core::post_action_wait::{accepts, POST_ACTION_WAIT_ARG};
    if let Some((name, args)) = step.as_object_mut().and_then(|step| step.iter_mut().next()) {
        if accepts(name) && !pacing.is_some_and(|value| value.trim().eq_ignore_ascii_case("full")) {
            args[POST_ACTION_WAIT_ARG] = json!("none");
        }
    }
    step
}

fn needs_edit_review(data: &Value) -> bool {
    use cua_driver_contract::ActionCommit;
    let step = &data["steps"][0];
    step["tool"] == "set_value"
        && matches!(
            step["committed"].as_str().and_then(ActionCommit::from_wire),
            Some(ActionCommit::Unproven | ActionCommit::NotCommitted)
        )
}

// A plan's original pixels can only be verified before its first input.
// A leading expectation is read-only. Later points still need a fresh
// authorized frame (including cross-process modal checks). A long edit
// also needs a baseline so a previous click cannot confirm the edit.
fn frame_check(actions: &[program::Action], i: usize, streaming: bool) -> Option<FrameCheck> {
    use program::Action;
    let action = &actions[i];
    // A streamed suffix may still introduce a coordinate. Check the anchor
    // before any mutation, and a fresh authorized surface on each step.
    if (streaming || !matches!(action, Action::Expect(_)))
        && actions[..i].iter().all(|a| matches!(a, Action::Expect(_)))
        && (streaming || actions.iter().any(Action::uses_pixels))
    {
        Some(FrameCheck::Anchor)
    } else if streaming || action.uses_pixels() || action.is_text_block() {
        Some(FrameCheck::Surface)
    } else {
        None
    }
}

// SetCursorPos queues mouse movement. Give the application its normal
// hover interval before the next step or read. An explicit final wait
// already controls when to observe. A stream may still append more steps.
#[cfg(target_os = "windows")]
fn needs_hover_dwell(turn: &Turn, i: usize, foreground: bool, streaming: bool) -> bool {
    foreground
        && matches!(turn.actions[i], program::Action::Hover(_))
        && (streaming
            || i + 1 < turn.actions.len()
            || (turn.wait_for.is_none() && turn.wait_ms == 0))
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
            self.driver.foreground
        }
    }

    fn delivery_notice(&self) -> &'static str {
        if self.driver.foreground {
            "Foreground delivery can change focus, move the pointer and show overlapping screen content."
        } else {
            "Background delivery cannot switch to foreground input."
        }
    }

    fn ready(&self) -> Option<(&View, &Camera)> {
        match &self.state {
            State::Ready(ready) => Some((&ready.0, &ready.1)),
            _ => None,
        }
    }

    async fn windows(&self, log: &mut Journal) -> Result<Windows> {
        Ok(self.discover(log).await?.0)
    }

    async fn compile(&self, view: &View, turn: &Turn) -> Result<Vec<Value>> {
        let desktop = if self.driver.foreground
            && turn
                .actions
                .iter()
                .any(|a| matches!(a, program::Action::Hover(_)))
        {
            let screen = call(&self.driver, "get_screen_size", json!({})).await?;
            ensure!(!screen.is_error, "desktop geometry unavailable");
            Some(
                serde_json::from_value(structured(&screen)?)
                    .context("foreground hover needs desktop geometry")?,
            )
        } else {
            None
        };
        view.compile(turn, self.menus(), desktop.as_ref())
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

    async fn check_row(&self, view: &View, index: u32) -> Result<()> {
        let result = call(
            &self.driver,
            "get_window_state",
            json!({
                "pid":view.pid, "window_id":view.window, "session":"live-lookup",
                "include_screenshot":false, "tree_format":"elements",
                "max_elements":cua_driver_core::window_state_view::DEFAULT_MAX_ELEMENTS
            }),
        )
        .await?;
        ensure!(!result.is_error, "could not verify control [{index}]");
        view.check_row(index, &structured(&result)?)
    }

    #[cfg(target_os = "macos")]
    async fn hover_preview(&self, parent: u64, popup: u64, now: &Windows) -> Result<Option<Value>> {
        if self.windows.contains_key(&popup)
            || now.len() != self.windows.len() + 1
            || !self.windows.keys().all(|id| now.contains_key(id))
            || self.windows[&parent]["bounds"] != now[&parent]["bounds"]
        {
            return Ok(None);
        }
        let pid = self.driver.target.pid;
        let tree = call(
            &self.driver,
            "get_window_state",
            json!({
                "pid":pid, "window_id":parent, "session":"live-lookup",
                "include_screenshot":false, "tree_format":"elements"
            }),
        )
        .await?;
        let bounds = &now[&popup]["bounds"];
        if tree.is_error || !help_tag(&structured(&tree)?, pid, parent, bounds) {
            return Ok(None);
        }
        let image = call(&self.driver, "get_window_state", json!({
            "pid":pid, "window_id":popup, "session":"live-preview", "display_only":true,
            "include_accessibility_tree":false, "include_screenshot":true,"max_image_dimension":1024
        })).await?;
        let data = structured(&image)?;
        if image.is_error
            || data["display_only"] != true
            || data["pid"] != pid
            || data["window_id"] != popup
            || data["window_bounds"] != *bounds
            || data["screenshot_frame_valid"] != true
        {
            return Ok(None);
        }
        window_image(popup, &image.images, &data, false).map(Some)
    }

    async fn dispatch(&self, window: u64, session: &str, step: Value) -> Result<ToolResult> {
        let mut args = json!({
            "pid":self.driver.target.pid,
            "window_id":window,
            "session":session,
            "delivery_mode":if self.driver.foreground {"foreground"} else {"background"}
        });
        let tool = if let Some(menu) = step.get("invoke_menu") {
            // invoke_menu is a direct SDK action, outside run_steps.
            args["path"] = menu["path"].clone();
            "invoke_menu"
        } else {
            let pacing = std::env::var(cua_driver_core::step_pacing::BATCH_PACING_ENV).ok();
            args["steps"] = Value::Array(vec![live_step(step, pacing.as_deref())]);
            "run_steps"
        };
        call(&self.driver, tool, args).await
    }

    async fn stop(&mut self) {
        if let State::Ready(ready) = std::mem::replace(&mut self.state, State::Stopped) {
            ready.1.close().await;
        }
        self.windows.clear();
        // A Stop that interrupted a turn dropped its watch without waiting.
        self.preview.latest.send_replace(None);
    }

    async fn turn(&mut self, turn: Turn, log: &mut Journal) {
        if matches!(self.state, State::Stopped) {
            return log.fail("session ended");
        }
        if turn.stop {
            self.stop().await;
            return log.push("Stopped. No actions sent. Previews discarded.");
        }
        let (view, mut camera) = match std::mem::replace(&mut self.state, State::Executing) {
            State::Ready(ready) => (Some(ready.0), Some(ready.1)),
            _ => (None, None),
        };
        let result = self.run_turn(turn, view, &mut camera, log).await;
        close(&mut camera).await;
        self.state = match result {
            Ok(Some((view, camera))) => State::Ready(Box::new((view, camera))),
            Ok(None) => State::Idle,
            Err(error)
                if matches!(self.state, State::Stopped) || self.driver.target.verify().is_err() =>
            {
                self.stop().await;
                return log.fail(error.to_string());
            }
            Err(error) => {
                log.fail(format!(
                    "{error}. Observe again before deciding whether to retry."
                ));
                State::Idle
            }
        };
    }

    /// One turn: an optional plan on the consumed view, an optional wait,
    /// and a new view of the selected window. The watch stays open only
    /// for the window of the returned view.
    async fn run_turn(
        &mut self,
        mut turn: Turn,
        view: Option<View>,
        camera: &mut Option<Camera>,
        log: &mut Journal,
    ) -> Result<Option<(View, Camera)>> {
        turn.validate_observation()?;
        let (mut now, front) = match self.discover(log).await {
            Ok(windows) => windows,
            Err(err) => {
                self.state = State::Stopped;
                return Err(err);
            }
        };
        let current = view.as_ref().map(|v| v.window);
        let selected = if turn.actions.is_empty() {
            if let Some(id) = turn.window {
                ensure!(now.contains_key(&id), "window outside authorized app");
            }
            if self.windows.is_empty() && turn.window.is_none() && now.len() > 1 && front.is_some()
            {
                log.push("Showing the frontmost window of this app.");
                front
            } else {
                turn.window
            }
        } else {
            let view = view.context("observe with {} before acting")?;
            match self.compile(&view, &turn).await {
                // A bad program consumes the view but doesn't end observation.
                // Never honor a window selector smuggled into an action turn.
                Err(err) => log.fail(err.to_string()),
                Ok(_) if !now.keys().eq(self.windows.keys()) => {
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
                Ok(_) if !stable(&self.windows, &now, view.window) => {
                    log.fail("Target window bounds changed before input.");
                }
                Ok(steps) => match camera.as_mut().filter(|c| !c.ended()) {
                    None => log.fail("View expired before input."),
                    Some(camera) => {
                        self.run_plan(&view, camera, &mut turn, steps, log).await?;
                        now = self.windows(log).await?;
                        #[cfg(feature = "experimental-realtime")]
                        if turn.continuation.is_some() && !stable(&self.windows, &now, view.window)
                        {
                            log.fail("Window changed during stream.");
                        }
                    }
                },
            }
            None
        };
        let mut next = selected.or_else(|| select(&self.windows, &now, current));
        let ms = match (turn.wait_for, turn.wait_ms) {
            (Some(_), 0) => 1500,
            (_, n) => n,
        };
        let hover = cfg!(target_os = "macos")
            && self.driver.foreground
            && !log.failed
            && matches!(turn.actions.last(), Some(program::Action::Hover(_)));
        if !log.failed
            && ms != 0
            && next == current
            && current.is_some_and(|id| stable(&self.windows, &now, id))
        {
            let end = Instant::now() + Duration::from_millis(ms);
            let until = turn.wait_for.unwrap_or(if hover {
                program::WaitFor::Window
            } else {
                program::WaitFor::Change
            });
            now = self.wait(camera.as_mut(), until, end, log).await?;
            next = select(&self.windows, &now, current);
        }
        #[cfg(target_os = "macos")]
        if let (true, Some(parent), Some(popup)) = (hover, current, next) {
            if let Some(image) = self.hover_preview(parent, popup, &now).await? {
                log.push("Native tooltip (read only). Use the following window view for input.");
                log.content.push(image);
                next = current;
            }
        }
        self.windows = now;
        if let Some(camera) = camera {
            camera.report(log, turn.replay);
        }
        // Retry only a cold start, never an unsupported surface. Keep the old
        // sampled camera through all input and verification on its view.
        let retry = camera
            .as_ref()
            .filter(|c| c.media.retry_ready())
            .map(|c| c.window);
        if let Some(old) =
            camera.take_if(|c| Some(c.window) != next || c.ended() || retry.is_some())
        {
            old.close().await;
        }
        // AX and capture can straddle a dialog appearing. Reconcile once
        // before issuing a new view, never replay the preceding actions.
        let mut observation = None;
        let mut walk_timeout = None;
        // A native stream this turn started. Restarting it would move the
        // windows again, so it survives one unstable observation.
        let mut started = false;
        for attempt in 0..2 {
            let Some(id) = next else { break };
            if camera.is_none() {
                let opened =
                    Camera::open(&self.driver, id, self.preview.clone(), retry == Some(id)).await?;
                started = opened.media == source::Media::Running;
                *camera = Some(opened);
                if started {
                    // Stream startup can be much slower than a snapshot.
                    // Re-establish the observation baseline while the stream
                    // is active. Input still requires a later, separate call.
                    let active =
                        startup_windows(&self.windows, async || self.windows(log).await).await?;
                    next = select(&self.windows, &active, Some(id));
                    self.windows = active;
                    if next != Some(id) {
                        close(camera).await;
                        continue;
                    }
                }
            }
            let mut args = turn.observation(self.driver.target.pid, id);
            if let Some(ms) = walk_timeout {
                args["timeout_ms"] = json!(ms);
            }
            let result = call(&self.driver, "get_window_state", args).await?;
            let after = if started {
                startup_windows(&self.windows, async || self.windows(log).await).await?
            } else {
                self.windows(log).await?
            };
            if stable(&self.windows, &after, id) {
                self.windows = after;
                ensure!(!result.is_error, "observation failed: {}", result.text);
                ensure!(
                    !camera.as_ref().is_some_and(Camera::ended),
                    "window stream ended during capture"
                );
                let data = structured(&result)?;
                if attempt == 0 && transient_gap(&result.images, &data) {
                    // Only repeat the read. The next attempt still verifies the
                    // process, window set, target bounds and stream lifetime.
                    check_surface(id, &data, self.driver.foreground)?;
                    walk_timeout = retry_walk_timeout(
                        &data,
                        cua_driver_core::walk_defaults::active().timeout_ms,
                    );
                    continue;
                }
                observation = Some((id, result, data));
                break;
            }
            next = select(&self.windows, &after, Some(id));
            self.windows = after;
            if next != Some(id) || !started {
                close(camera).await;
            }
        }
        let mut listed = self.windows.clone();
        for w in listed.values_mut() {
            let title = w["title"].as_str().unwrap_or_default();
            w["title"] = json!(title.chars().take(160).collect::<String>());
        }
        log.push(format!("Windows in authorized app: {}", json!(listed)));
        let Some((id, result, data)) = observation else {
            if next.is_some() {
                log.fail("Windows are still changing. Observe again before continuing.");
            } else {
                log.push("Choose one listed window with {\"window\":ID} before acting.");
            }
            return Ok(None);
        };
        let mut camera = camera.take().context("window watch closed")?;
        match self.observe(id, result, data, &mut camera, turn.image_only, log) {
            Ok(view) => Ok(Some((view, camera))),
            Err(error) => {
                camera.close().await;
                Err(error)
            }
        }
    }

    async fn wait(
        &self,
        camera: Option<&mut Camera>,
        until: program::WaitFor,
        end: Instant,
        log: &mut Journal,
    ) -> Result<Windows> {
        let Some(camera) = camera else {
            return self.windows(log).await;
        };
        // A new modal need not damage its parent. Check the authorized
        // window list while waiting without walking the AX tree.
        loop {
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
            if changed || !stable(&self.windows, &now, camera.window) || Instant::now() >= end {
                return Ok(now);
            }
        }
    }

    #[cfg(feature = "experimental-realtime")]
    // A gap between deltas is part of the same 10-second plan. Do not
    // renew its camera, rebind rows, or make the rest of the plan actionable
    // after a dialog appears while waiting.
    async fn next_step(
        &self,
        view: &View,
        camera: &Camera,
        turn: &mut Turn,
        deadline: Instant,
        log: &mut Journal,
    ) -> Result<Option<Value>> {
        let Some(queue) = turn.continuation.as_mut() else {
            return Ok(None);
        };
        let action = loop {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => bail!("10-second plan deadline reached"),
                step = queue.recv() => break step.context("stream closed")?,
                _ = tokio::time::sleep(Duration::from_millis(80)) => {
                    ensure!(stable(&self.windows, &self.windows(log).await?,view.window), "window changed");
                    ensure!(!camera.ended() && camera.fault().is_none(),"surface lost");
                }
            }
        };
        let Some(action) = action else {
            return Ok(None);
        };
        ensure!(turn.actions.len() < 12, "at most 12 actions");
        log.extend();
        let mut next = Turn {
            view: turn.view,
            actions: vec![action],
            ..Turn::default()
        };
        let step = self.compile(view, &next).await?.remove(0);
        turn.actions.append(&mut next.actions);
        Ok(Some(step))
    }

    #[cfg(not(feature = "experimental-realtime"))]
    async fn next_step(
        &self,
        _view: &View,
        _camera: &Camera,
        _turn: &mut Turn,
        _deadline: Instant,
        _log: &mut Journal,
    ) -> Result<Option<Value>> {
        Ok(None)
    }

    async fn run_plan(
        &self,
        view: &View,
        camera: &mut Camera,
        turn: &mut Turn,
        steps: Vec<Value>,
        log: &mut Journal,
    ) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        #[cfg(feature = "experimental-realtime")]
        let streaming = turn.continuation.is_some();
        #[cfg(not(feature = "experimental-realtime"))]
        let streaming = false;
        if streaming {
            for session in ["live-actor", "live-lookup"] {
                let result = call(
                    &self.driver,
                    "set_agent_cursor_enabled",
                    json!({"session":session,"enabled":false}),
                )
                .await?;
                ensure!(!result.is_error, "cannot disable cursor overlay");
            }
        }
        let mut compiled = steps.into_iter();
        #[cfg(target_os = "windows")]
        let mut click_anchors = Vec::new();
        for i in 0..=12 {
            let step = match compiled.next() {
                Some(step) => step,
                None => {
                    let Some(step) = self.next_step(view, camera, turn, deadline, log).await?
                    else {
                        break;
                    };
                    step
                }
            };
            let actions = &turn.actions;
            let action = &actions[i];
            let n = i + 1;
            if let Some(index) = action.row().filter(|_| i > 0) {
                if let Err(reason) = self.check_row(view, index).await {
                    log.fail(format!("Stopped before action {n}: {reason}."));
                    break;
                }
            }
            let check = frame_check(actions, i, streaming);
            if let Some(check) = check {
                if let Err(reason) = camera.verify_pixels(check).await {
                    log.fail(format!("Stopped before action {n}: {reason}."));
                    break;
                }
                #[cfg(target_os = "windows")]
                if check == FrameCheck::Anchor {
                    match view.click_anchors(actions) {
                        Ok(anchors) => click_anchors = anchors,
                        Err(reason) => {
                            log.fail(format!("Stopped before action {n}: {reason}."));
                            break;
                        }
                    }
                }
            }
            let refusal = if (i > 0 || check.is_some())
                && !stable(&self.windows, &self.windows(log).await?, view.window)
            {
                Some("window changed".to_owned())
            } else if Instant::now() >= deadline {
                Some("10-second plan deadline reached".to_owned())
            } else if camera.ended() {
                Some("window stream ended".to_owned())
            } else {
                // A capture after this view could not see the window.
                camera.fault()
            };
            if let Some(reason) = refusal {
                log.fail(format!("Stopped before action {n}: {reason}."));
                break;
            }
            let started = Instant::now();
            log.begin(action);
            #[cfg(target_os = "macos")]
            if self.driver.foreground && matches!(action, program::Action::Hover(_)) {
                let result = call(
                    &self.driver,
                    "bring_to_front",
                    json!({"pid":view.pid,"window_id":view.window}),
                )
                .await?;
                let data = structured(&result)?;
                if result.is_error
                    || data["activated"] != true
                    || data["pid"] != view.pid
                    || data["window_id"] != view.window
                    || data["exact_window_effect"]["verified"] != true
                {
                    log.fail(format!(
                        "Action {n}: could not verify foreground window. Pointer not moved."
                    ));
                    log.receipt(false);
                    break;
                }
                log.push(format!(
                    "Action {n}: activated window {} for hover.",
                    view.window
                ));
                camera.verify_pixels(FrameCheck::Surface).await?;
                ensure!(
                    stable(&self.windows, &self.windows(log).await?, view.window)
                        && Instant::now() < deadline
                        && !camera.ended()
                        && camera.fault().is_none(),
                    "window changed or expired after activation; pointer not moved"
                );
            }
            let dispatch = self.dispatch(view.window, action.session(), step);
            #[cfg(target_os = "windows")]
            let dispatch = platform_windows::input::mouse::ClickAnchor::scope(
                click_anchors.get(i).copied().flatten(),
                dispatch,
            );
            let reply = dispatch.await?;
            let data = if reply.is_error {
                structured(&reply).unwrap_or_default()
            } else {
                structured(&reply)?
            };
            let direct = matches!(action, program::Action::Menu(_));
            let ok = !reply.is_error && dispatched(direct, &data);
            let hint = failure_hint(reply.error_code.as_deref(), &data["steps"][0]);
            if let Some(message) = hint.filter(|_| !ok) {
                log.push(format!("Action {n}: {message}"));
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
            #[cfg(target_os = "windows")]
            if needs_hover_dwell(turn, i, self.driver.foreground, streaming) {
                let dwell = platform_windows::input::mouse::hover_dwell();
                tokio::time::sleep_until((Instant::now() + dwell).min(deadline)).await;
            }
            if (streaming || n < actions.len()) && needs_edit_review(&data) {
                log.fail(format!(
                    "Stopped after action {n}: edit sent but not confirmed. Check the rendered value before continuing."
                ));
                break;
            }
            if action.is_text_block() {
                // An app may still be processing queued keys after
                // type_text returns. Do not blindly advance past that edit.
                let until = (Instant::now() + Duration::from_millis(1500)).min(deadline);
                if !camera.response_since(started, until).await {
                    let pending = format!("Action {n}: text was sent but no new visual response was seen. The result is uncertain.");
                    if streaming || n < actions.len() {
                        log.fail(pending);
                        break;
                    }
                    log.push(pending);
                }
            }
        }
        Ok(())
    }

    fn observe(
        &mut self,
        id: u64,
        r: ToolResult,
        data: Value,
        camera: &mut Camera,
        image_only: bool,
        log: &mut Journal,
    ) -> Result<View> {
        let frame = window_image(id, &r.images, &data, self.driver.foreground)?;
        self.views += 1;
        let pixels = if data["screenshot_frame_valid"] == true {
            data["screenshot_width"]
                .as_u64()
                .zip(data["screenshot_height"].as_u64())
        } else {
            None
        };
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
        let view = View {
            pid: self.driver.target.pid,
            rows: program::rows(&data),
            id: self.views,
            window: id,
            // Some SDKs preserve an earlier snapshot on a capture-only
            // read. It cannot supply rows for an image-only live view.
            snapshot: if image_only {
                None
            } else {
                data["snapshot_id"].as_str().map(str::to_owned)
            },
            pixels,
            bounds: serde_json::from_value(data["window_bounds"].clone()).ok(),
        };
        log.push(format!(
            "Current view {} · window {id}. {}\n{}",
            view.id,
            if log.failed {
                "Plan stopped. Check the result before continuing."
            } else {
                "Check the outcome before claiming success."
            },
            tree
        ));
        if partial && transient_gap(&r.images, &data) {
            log.push("Accessibility timed out before returning controls. Observe again with {} to refresh them.");
        } else if partial {
            log.push("Partial accessibility context. Use query to find omitted controls by text.");
        }
        if pixels.is_none() {
            log.push("Image for observation only. Coordinate input unavailable.");
        }
        if camera.renew(&frame) {
            log.push(format!(
                "Watching via {}. {} Use only the current image for input.",
                camera.backend,
                self.delivery_notice()
            ));
        }
        log.content.push(frame);
        Ok(view)
    }
}

async fn close(camera: &mut Option<Camera>) {
    if let Some(camera) = camera.take() {
        camera.close().await;
    }
}

/// Run `cua-driver mcp --live`. Returns the process exit status.
pub(crate) fn main(grant: Grant) -> i32 {
    let run = move || match run(grant) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("cua-driver live: {error}");
            1
        }
    };
    // A headless stdio host has no AppKit overlay to service the main
    // dispatch queue. Keep it available to ScreenCaptureKit and the window
    // observer while the worker owns the session.
    #[cfg(target_os = "macos")]
    {
        use crate::platform_main::PlatformMainHooks;
        crate::Platform::run_long_lived(run, || {
            core_foundation::runloop::CFRunLoop::run_current();
            dispatch2::dispatch_main()
        })
    }
    #[cfg(not(target_os = "macos"))]
    run()
}

fn run(Grant { pid, foreground }: Grant) -> Result<()> {
    // Typed envelopes would bypass this transport's turn and preview rules.
    ensure!(
        !crate::mcp_envelope::configured()?,
        "--live cannot be combined with CUA_DRIVER_MCP_ENVELOPES=1"
    );
    let target = Arc::new(target::Target::bind(pid)?);
    crate::configure_startup_permission_mode(None, false, None, false, &[])?;
    let driver = Driver {
        sdk: crate::direct_driver()?,
        target,
        foreground,
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(session(driver))
}

async fn session(driver: Driver) -> Result<()> {
    let (preview, viewer) = preview::channel();
    let mut live = Live {
        preview,
        driver,
        windows: Windows::new(),
        views: 0,
        state: State::Idle,
    };
    let result = transport::serve(&mut live, viewer).await;
    live.driver.sdk.shutdown().await?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "windows")]
    #[test]
    fn only_physical_hovers_without_a_following_wait_need_a_dwell() {
        let mut turn: Turn = serde_json::from_value(json!({
            "actions":[{"hover":[5,8]}, {"key":"tab"}, {"hover":[7,9]}]
        }))
        .unwrap();
        assert!(!needs_hover_dwell(&turn, 0, false, false));
        assert!(!needs_hover_dwell(&turn, 1, true, false));
        assert!(needs_hover_dwell(&turn, 2, true, false));
        turn.wait_ms = 900;
        assert!(needs_hover_dwell(&turn, 0, true, false));
        assert!(!needs_hover_dwell(&turn, 2, true, false));
        turn.wait_ms = 0;
        turn.wait_for = Some(program::WaitFor::Window);
        assert!(!needs_hover_dwell(&turn, 2, true, false));
        assert!(needs_hover_dwell(&turn, 2, true, true));
    }

    #[test]
    fn only_uncertain_replacements_interrupt_a_live_plan() {
        let review = |tool: &str, commit: &str| {
            needs_edit_review(&json!({"ok":true,"steps":[{"tool":tool,"committed":commit}]}))
        };
        assert!(review("set_value", "unproven"));
        assert!(review("set_value", "not_committed"));
        assert!(!review("set_value", "committed"));
        assert!(!review("type_text", "unproven"));
        assert!(!needs_edit_review(
            &json!({"ok":true,"steps":[{"tool":"set_value"}]})
        ));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn only_an_exact_help_tag_in_the_authorized_tree_is_a_tooltip() {
        let bounds = json!({"x":100,"y":200,"width":160,"height":20});
        let mut tree = json!({"pid":42,"window_id":9,"elements":[{
            "role":"AXHelpTag","frame":{"x":100.0,"y":200.0,"w":160.0,"h":20.0}
        }]});
        assert!(help_tag(&tree, 42, 9, &bounds));
        assert!(!help_tag(&tree, 43, 9, &bounds));
        assert!(!help_tag(&tree, 42, 8, &bounds));
        assert!(!help_tag(&tree, 42, 9, &Value::Null));
        tree["degraded"] = json!(true);
        assert!(!help_tag(&tree, 42, 9, &bounds));
        tree["degraded"] = json!(false);
        tree["elements"][0]["frame"]["x"] = json!(99);
        assert!(!help_tag(&tree, 42, 9, &bounds));
        tree["elements"][0]["frame"]["x"] = json!(100);
        tree["elements"][0]["role"] = json!("AXSheet");
        assert!(!help_tag(&tree, 42, 9, &bounds));
    }

    #[test]
    fn only_live_actions_with_a_detachable_report_can_skip_the_wait() {
        let click = json!({"click":{"element_token":"s00000001:2"}});
        let mut expected = click.clone();
        if cfg!(target_os = "macos") {
            expected["click"]["post_action_wait"] = json!("none");
        }
        assert_eq!(live_step(click.clone(), None), expected);
        assert_eq!(live_step(click.clone(), Some(" FULL ")), click);
        for step in [
            json!({"expect":{"text":"Saved"}}),
            json!({"move_cursor":{"x":1,"y":2}}),
        ] {
            assert_eq!(live_step(step.clone(), None), step);
        }
    }

    #[test]
    fn pixel_plans_check_drift_before_input_then_only_require_safe_frames() {
        use FrameCheck::{Anchor, Surface};
        let turn: Turn = serde_json::from_value(json!({"actions":[
            {"expect":"Ready"}, {"key":"tab"}, {"click":[8,9]},
            {"type":{"point":[10,20],"value":"hello"}}, {"insert":"a\nb"}
        ]}))
        .unwrap();
        assert_eq!(frame_check(&turn.actions[1..2], 0, true), Some(Anchor));
        assert_eq!(frame_check(&turn.actions[1..], 1, true), Some(Surface));
        let checks = |a: &[program::Action]| {
            (0..a.len())
                .map(|i| frame_check(a, i, false))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            checks(&turn.actions),
            [
                None,
                Some(Anchor),
                Some(Surface),
                Some(Surface),
                Some(Surface)
            ]
        );
        assert_eq!(checks(&turn.actions[2..4]), [Some(Anchor), Some(Surface)]);
        assert_eq!(checks(&turn.actions[..2]), [None, None]);
    }

    #[test]
    fn window_stability_tracks_membership_and_only_target_bounds() {
        let before = Windows::from([
            (1, json!({"title":"Document","bounds":{"x":1}})),
            (2, json!({"title":"Inbox","bounds":{"x":3}})),
        ]);
        let mut now = before.clone();
        now.get_mut(&1).unwrap()["title"] = json!("Document *");
        now.get_mut(&2).unwrap()["bounds"]["x"] = json!(8);
        assert!(stable(&before, &now, 1));
        assert!(!stable(&before, &now, 2));
        now.remove(&2);
        assert!(!stable(&before, &now, 1));
        assert!(!stable(&now, &before, 1));
        now.insert(3, before[&2].clone());
        assert!(!stable(&before, &now, 1));
    }

    #[test]
    fn only_a_refused_lookup_can_suggest_a_new_row() {
        let mut step = json!({"phase":"find","code":"ambiguous"});
        assert_eq!(
            failure_hint(None, &step),
            Some("Ambiguous name. No input sent for this action. Choose a numbered row from the new view or use a more exact name.")
        );
        assert_eq!(
            failure_hint(Some("background_unavailable"), &step),
            Some("background_unavailable. Only the host can grant foreground input.")
        );
        step["phase"] = json!("action");
        assert_eq!(failure_hint(None, &step), None);
        assert_eq!(failure_hint(None, &json!({"message":"ambiguous"})), None);
    }

    #[test]
    fn only_a_missing_frame_or_empty_timed_out_tree_gets_a_second_read() {
        let image = ImageContent {
            mime_type: "image/png".into(),
            data_base64: "eA==".into(),
        };
        let one = std::slice::from_ref(&image);
        let mut data = json!({"truncated":true,"truncation_reason":"timeout","element_count":0});
        assert!(transient_gap(one, &data));
        assert_eq!(retry_walk_timeout(&data, None), None);
        data["timeout_ms"] = json!(1000);
        assert_eq!(
            retry_walk_timeout(&data, None),
            cfg!(target_os = "windows").then_some(5_000)
        );
        assert_eq!(retry_walk_timeout(&data, Some(1000)), None);
        data["timeout_ms"] = json!(500);
        assert_eq!(retry_walk_timeout(&data, None), None);
        data["timeout_ms"] = json!(1000);
        assert!(!transient_gap(&[], &data));
        assert!(!transient_gap(&[image.clone(), image.clone()], &data));
        data["element_count"] = json!(1);
        assert!(!transient_gap(one, &data));
        assert_eq!(retry_walk_timeout(&data, None), None);
        data["element_count"] = json!(0);
        data["truncation_reason"] = json!("node_budget");
        assert!(!transient_gap(one, &data));
        assert_eq!(retry_walk_timeout(&data, None), None);
        assert!(!transient_gap(one, &json!({"element_count":0})));
        assert!(transient_gap(
            &[],
            &json!({"screenshot_error":"capture timed out"})
        ));
    }

    #[test]
    fn screen_crops_need_foreground_and_never_bypass_a_modal() {
        let shot = [ImageContent {
            mime_type: "image/png".into(),
            data_base64: "eA==".into(),
        }];
        let data = json!({"screenshot_composited":true});
        assert_eq!(
            window_image(1, &shot, &data, false)
                .unwrap_err()
                .to_string(),
            "a window-only capture is unavailable"
        );
        assert_eq!(window_image(1, &shot, &data, true).unwrap()["data"], "eA==");
        for foreground in [true, false] {
            let mut owner = json!({"window_enabled":false, "owned_windows":[{"window_id":2}]});
            assert_eq!(
                window_image(1, &shot, &owner, foreground)
                    .unwrap_err()
                    .to_string(),
                "a modal dialog blocks this window"
            );
            owner["window_enabled"] = json!(true);
            assert!(window_image(1, &shot, &owner, foreground).is_ok());
            let data = json!({"dialogs":[{"modal":true, "transient_for":1}],
                "screenshot_composited":foreground});
            assert_eq!(
                window_image(1, &shot, &data, foreground)
                    .unwrap_err()
                    .to_string(),
                "a modal dialog blocks this window"
            );
            assert_eq!(
                window_image(2, &shot, &data, foreground).unwrap()["data"],
                "eA=="
            );
        }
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

    #[tokio::test]
    async fn stream_start_keeps_the_target_until_the_sharing_widget_is_identified() {
        let mut data = json!({"windows":[{"pid":5,"window_id":1},{"pid":5,"window_id":2}]});
        let original = authorized_windows(&data, 5).unwrap().0;
        data["windows"].as_array_mut().unwrap().push(json!({
            "pid":5,"window_id":3,"layer":0,"bounds":{"width":52,"height":20}
        }));
        let pending = authorized_windows(&data, 5).unwrap().0;
        data["windows"][2]["kind"] = cua_driver_contract::WINDOW_KIND_SHARING_INDICATOR.into();
        let classified = authorized_windows(&data, 5).unwrap().0;
        let mut snapshots = [pending.clone(), pending, classified].into_iter();
        let active = startup_windows(&original, async || Ok(snapshots.next().unwrap()))
            .await
            .unwrap();
        assert_eq!(active, original);
        assert_eq!(select(&original, &active, Some(1)), Some(1));
    }

    #[tokio::test]
    async fn stream_start_does_not_hide_a_persistent_new_window() {
        let original = Windows::from([(1, "main".into())]);
        let mut dialog = original.clone();
        dialog.insert(2, json!({"bounds":{"width":52,"height":20}}));
        let active = startup_windows(&original, async || Ok(dialog.clone()))
            .await
            .unwrap();
        assert_eq!(select(&original, &active, Some(1)), Some(2));
        assert!(!stable(&original, &active, 1));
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
