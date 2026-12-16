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
use camera::{Camera, FrameCheck};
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
    ensure!(
        !data["dialogs"]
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
        frame.data_base64.len() <= 3 * 1024 * 1024,
        "oversized frame"
    );
    Ok(json!({"type":"image","mimeType":frame.mime_type,"data":frame.data_base64}))
}

fn text(s: impl AsRef<str>) -> Value {
    json!({"type":"text","text":s.as_ref()})
}

struct Live {
    preview: preview::Publisher,
    driver: Driver,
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

// A direct action receipt reports dispatch through effect, whereas
// run_steps reports ok. Neither means the app achieved the desired result.
fn dispatched(direct: bool, data: &Value) -> bool {
    if direct {
        matches!(data["effect"].as_str(), Some("confirmed" | "unverifiable"))
    } else {
        data["ok"] == true
    }
}

// A plan's original pixels can only be verified before its first input.
// A leading expectation is read-only. Later points still need a fresh
// authorized frame (including cross-process modal checks). A long edit
// also needs a baseline so a previous click cannot confirm the edit.
fn frame_check(actions: &[program::Action], i: usize) -> Option<FrameCheck> {
    use program::Action;
    let action = &actions[i];
    if !matches!(action, Action::Expect(_))
        && actions[..i].iter().all(|a| matches!(a, Action::Expect(_)))
        && actions.iter().any(Action::uses_pixels)
    {
        Some(FrameCheck::Anchor)
    } else if action.uses_pixels() || action.is_text_block() {
        Some(FrameCheck::Surface)
    } else {
        None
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

    async fn dispatch(&self, window: u64, session: &str, step: &Value) -> Result<ToolResult> {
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
                log.push("Showing the frontmost window of this app.");
                front
            } else {
                turn.window
            }
        } else {
            let view = self.view.take().context("observe with {} before acting")?;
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
                Ok(_) if self.camera.as_ref().is_none_or(Camera::ended) => {
                    log.fail("View expired before input.");
                }
                Ok(steps) => {
                    self.run_plan(&view, &turn.actions, steps, log).await?;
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
        if !log.failed
            && ms != 0
            && next == current
            && current.is_some_and(|id| stable(&self.windows, &now, id))
        {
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
                let prepared = Source::prepare(&self.driver, id).await?;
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
            if stable(&self.windows, &after, id) {
                self.windows = after;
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
            self.observe(id, result, source, turn.image_only, log)?;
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
            let window = camera.window;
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
            if changed || !stable(&self.windows, &now, window) || Instant::now() >= end {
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
        for (i, (action, step)) in actions.iter().zip(steps).enumerate() {
            // A dialog must never inherit the rest of its parent's plan.
            let n = i + 1;
            let check = frame_check(actions, i);
            if let Some(check) = check {
                let camera = self.camera.as_mut().context("preview stopped")?;
                if let Err(reason) = camera.verify_pixels(check).await {
                    log.fail(format!("Stopped before action {n}: {reason}."));
                    break;
                }
            }
            let refusal = if (i > 0 || check.is_some())
                && !stable(&self.windows, &self.windows(log).await?, view.window)
            {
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
            let started = Instant::now();
            log.begin(action);
            let reply = self.dispatch(view.window, action.session(), &step).await?;
            let data = if reply.is_error {
                structured(&reply).unwrap_or_default()
            } else {
                structured(&reply)?
            };
            let direct = matches!(action, program::Action::Menu(_));
            let ok = !reply.is_error && dispatched(direct, &data);
            if !ok
                && (reply.error_code.as_deref() == Some("background_unavailable")
                    || data["steps"][0]["code"] == "background_unavailable")
            {
                // The SDK can recommend explicit foreground escalation. A
                // live actor has no authority to change the host's grant.
                log.push(format!(
                    "Action {n}: background_unavailable. Only the host can grant foreground input."
                ));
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
            if action.is_text_block() {
                // An app may still be processing queued keys after
                // type_text returns. Do not blindly advance past that edit.
                let camera = self.camera.as_mut().context("preview stopped")?;
                let until = (Instant::now() + Duration::from_millis(1500)).min(deadline);
                if !camera.response_since(started, until).await {
                    let pending = format!("Action {n}: text was sent but no new visual response was seen. The result is uncertain.");
                    if n < actions.len() {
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
        source: Option<Source>,
        image_only: bool,
        log: &mut Journal,
    ) -> Result<()> {
        let data = structured(&r)?;
        let frame = window_image(id, &r.images, &data, self.driver.foreground)?;
        self.generation += 1;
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
        self.view = Some(View {
            pid: self.driver.target.pid,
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
            bounds: serde_json::from_value(data["window_bounds"].clone()).ok(),
        });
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
            log.push("Partial accessibility context. Use query to find omitted controls by text.");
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
        log.content.push(frame);
        Ok(())
    }
}

pub(super) fn run(pid: u32, foreground: bool) -> Result<()> {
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
    fn pixel_plans_check_drift_before_input_then_only_require_safe_frames() {
        use FrameCheck::{Anchor, Surface};
        let turn: Turn = serde_json::from_value(json!({"actions":[
            {"expect":"Ready"}, {"key":"tab"}, {"click":[8,9]},
            {"type":{"point":[10,20],"value":"hello"}}, {"insert":"a\nb"}
        ]}))
        .unwrap();
        let checks =
            |a: &[program::Action]| (0..a.len()).map(|i| frame_check(a, i)).collect::<Vec<_>>();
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
    fn menu_and_batch_receipts_have_distinct_success_fields() {
        let sent = json!({"effect":"unverifiable"});
        assert!(dispatched(true, &sent));
        assert!(!dispatched(false, &sent));
        assert!(!dispatched(true, &json!({"effect":"refused"})));
        assert!(!dispatched(true, &json!({"ok":true})));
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
