// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Desktop mode: `computer` on a whole display instead of one app.
//!
//! The actor sees one picture of the display, with excluded apps blacked out,
//! and names points in that picture. The core maps them to the display and
//! checks who is under each one. There are no numbered controls, and every
//! action uses the real pointer and keyboard, so a host has to allow it.
//!
//! A view is single use, as in app mode, and it also expires when a window
//! opens, closes, moves or changes place in the stack.

use super::{dispatched, failure_receipt, invoke, os, program, structured, Driver, Journal, Live};
use anyhow::{bail, ensure, Context, Result};
use cua_driver_core::desktop_state::DesktopMode;
use cua_driver_sdk::ToolResult;
use program::{Action, Control, Turn, WaitFor};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::time::Instant;

/// Reads and input share it, so points map through the picture they came from.
const SESSION: &str = "live-desktop";
/// What `get_desktop_state` uses by default.
const DEFAULT_WIDTH: u32 = 1568;
/// Time for the screen to react before the next picture.
const SETTLE: Duration = Duration::from_millis(200);
const PLAN_LIMIT: Duration = Duration::from_secs(10);
const LISTED_WINDOWS: usize = 30;

pub(super) const NOT_ALLOWED: &str = "desktop_mode_not_allowed";

/// The display the actor chose.
pub(super) struct Screen {
    /// `None` for the main display.
    display: Option<String>,
    view: Option<View>,
}

/// One picture, until something is done with it.
struct View {
    id: u64,
    size: (u64, u64),
    stack: Value,
}

/// Each display as `apps` lists it: size in input units, and the scale to
/// physical pixels.
pub(super) fn displays(data: &Value) -> Vec<Value> {
    let listed = data["monitors"].as_array().map(|monitors| {
        monitors
            .iter()
            .filter(|monitor| monitor["powered"] == true && !monitor["width"].is_null())
            .map(|monitor| {
                json!({"id":monitor["display_id"], "width":monitor["width"],
                    "height":monitor["height"], "scale":monitor["scale"],
                    "primary":monitor["primary"]})
            })
            .collect::<Vec<_>>()
    });
    listed.filter(|all| !all.is_empty()).unwrap_or_else(|| {
        vec![
            json!({"id":"primary", "width":data["width"], "height":data["height"],
            "scale":data["scale_factor"], "primary":true}),
        ]
    })
}

/// What has to stay the same for a point to mean what it did in the picture.
fn stack(windows: &Value) -> Value {
    let mut rows: Vec<_> = windows["windows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|w| w["is_on_screen"] != false && w["pid"] != std::process::id())
        .collect();
    rows.sort_by_key(|w| std::cmp::Reverse(w["z_index"].as_i64()));
    rows.iter()
        .map(|w| json!([w["window_id"], w["bounds"]]))
        .collect()
}

fn describe(windows: &Value) -> String {
    let mut rows: Vec<_> = windows["windows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|w| w["is_on_screen"] != false && !super::auxiliary_window(w))
        .collect();
    rows.sort_by_key(|w| std::cmp::Reverse(w["z_index"].as_i64()));
    let rows: Vec<_> = rows
        .iter()
        .take(LISTED_WINDOWS)
        .map(|w| {
            let title: String = w["title"].as_str().unwrap_or("").chars().take(80).collect();
            json!({"pid":w["pid"], "app":w["app_name"], "title":title})
        })
        .collect();
    format!("Windows, frontmost first: {}", json!(rows))
}

impl View {
    fn point(&self, [x, y]: [u32; 2]) -> Result<()> {
        ensure!(
            u64::from(x) < self.size.0 && u64::from(y) < self.size.1,
            "point outside the latest desktop picture"
        );
        Ok(())
    }

    fn control(&self, control: &Control) -> Result<[u32; 2]> {
        let Control::Pixel(point) = control else {
            bail!("Desktop mode has no numbered or named controls. Use a point [x,y], or select the app with apps");
        };
        self.point(*point)?;
        Ok(*point)
    }

    /// The core calls of one action, in order. The core does all coordinate
    /// math, so points stay as the actor wrote them.
    fn compile(&self, action: &Action) -> Result<Vec<(&'static str, Value)>> {
        let click = |[x, y]: [u32; 2], more: Value| {
            let mut args = json!({"x":x, "y":y});
            args.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            ("click", args)
        };
        Ok(match action {
            Action::Click(c) => vec![click(self.control(c)?, json!({}))],
            Action::DoubleClick(c) => vec![click(self.control(c)?, json!({"count":2}))],
            Action::RightClick(c) => vec![click(self.control(c)?, json!({"button":"right"}))],
            Action::Hover(point) => {
                self.point(*point)?;
                let mut args = json!({"x":point[0], "y":point[1]});
                if let Some(dwell) = os::move_dwell_ms() {
                    args["dwell_ms"] = json!(dwell);
                }
                vec![("hover", args)]
            }
            Action::Drag([x, y, u, v]) => {
                self.point([*x, *y])?;
                self.point([*u, *v])?;
                vec![("drag", json!({"from_x":x, "from_y":y, "to_x":u, "to_y":v}))]
            }
            Action::Scroll((x, y, direction, amount)) => {
                self.point([*x, *y])?;
                program::check_scroll(direction, *amount)?;
                vec![(
                    "scroll",
                    json!({"x":x, "y":y, "direction":direction, "amount":amount}),
                )]
            }
            // Focus the field first. Keys then go to whatever has focus, and
            // the core checks who that is.
            Action::Type((c, text)) => vec![
                click(self.control(c)?, json!({})),
                ("type_text", json!({"text":text})),
            ],
            Action::Insert(text) => {
                ensure!(!text.is_empty(), "empty insertion");
                vec![("type_text", json!({"text":text}))]
            }
            Action::Key(press) => vec![("press_key", press.compile()?)],
            Action::Shortcut(name) => vec![("press_key", program::shortcut(name)?)],
            Action::Set(_) | Action::Menu(_) | Action::Expect(_) => bail!(
                "{} needs an app. Select one with apps, or use points, type and key here",
                action.name()
            ),
        })
    }
}

impl Live {
    /// Point `computer` at a whole display. The app's view, watch and preview
    /// end, as when another app is selected.
    pub(super) async fn select_desktop(&mut self, display: Option<String>) -> Result<String> {
        ensure!(!self.scoped, "this session is locked to its --pid process");
        let listed = self.displays().await?;
        let chosen = match &display {
            None => listed
                .iter()
                .find(|d| d["primary"] == true)
                .or(listed.first()),
            Some(id) => listed
                .iter()
                .find(|d| d["id"] == id.as_str() || id == "primary" && d["primary"] == true),
        };
        let chosen = chosen.with_context(|| {
            format!(
                "no display {:?}. Displays: {}",
                display.as_deref().unwrap_or("primary"),
                json!(listed)
            )
        })?;
        let name = chosen["id"].as_str().unwrap_or("primary").to_owned();
        self.stop().await;
        self.driver.target = super::target::Target::unbound().into();
        self.screen = Some(Screen {
            display,
            view: None,
        });
        let input = if self.driver.desktop {
            ""
        } else {
            " You can look but not act: the host has not allowed desktop input."
        };
        Ok(format!(
            "Selected desktop (display {name}). Observe it with computer({{}}).{input}"
        ))
    }

    pub(super) async fn displays(&self) -> Result<Vec<Value>> {
        let reply = invoke(
            &self.driver,
            "get_desktop_state",
            json!({"metadata_only":"display"}),
        )
        .await?;
        ensure!(!reply.is_error, "displays unavailable: {}", reply.text);
        Ok(displays(&structured(&reply)?))
    }

    pub(super) fn desktop_view(&self) -> Option<u64> {
        Some(self.screen.as_ref()?.view.as_ref()?.id)
    }

    /// The view the last turn returned, if no action has used it.
    pub(super) fn latest_view(&self) -> Option<u64> {
        match &self.state {
            _ if self.screen.is_some() => self.desktop_view(),
            super::State::Ready(ready) => Some(ready.0.id),
            _ => None,
        }
    }

    async fn on_screen(&self) -> Result<Value> {
        let reply = invoke(&self.driver, "list_windows", json!({"on_screen_only":true})).await?;
        ensure!(!reply.is_error, "window discovery failed: {}", reply.text);
        structured(&reply)
    }

    /// One turn on the selected display: an optional plan on the consumed
    /// view, an optional wait, and a new picture.
    pub(super) async fn desktop_turn(&mut self, turn: Turn, log: &mut Journal) {
        let view = self.screen.as_mut().and_then(|screen| screen.view.take());
        if let Err(error) = self.run_desktop_turn(turn, view, log).await {
            log.fail(format!(
                "{error}. Observe again before deciding whether to retry."
            ));
        }
    }

    async fn run_desktop_turn(
        &mut self,
        turn: Turn,
        view: Option<View>,
        log: &mut Journal,
    ) -> Result<()> {
        ensure!(turn.wait_ms <= 3000, "wait exceeds 3000 ms");
        ensure!(
            turn.query.is_none() && !turn.replay && turn.window.is_none(),
            "query, window and replay need an app. Select one with apps"
        );
        let capture = turn.capture(self.driver.image)?;
        let width = turn.max_width.unwrap_or(DEFAULT_WIDTH);
        if !turn.actions.is_empty() {
            if !self.driver.desktop {
                // Say why, once, and still show the screen.
                log.refuse(
                    NOT_ALLOWED,
                    None,
                    "desktop_mode_not_allowed: the host does not allow desktop input. Start \
                     cua-driver mcp with --allow-desktop, or select an app with apps.",
                );
            } else {
                let view = view.context("observe with {} before acting")?;
                ensure!(turn.view == Some(view.id), "stale or missing view");
                self.run_desktop_plan(&view, &turn.actions, log).await?;
            }
        }
        self.settle(&turn).await?;
        self.show(capture, width, log).await
    }

    async fn run_desktop_plan(
        &self,
        view: &View,
        actions: &[Action],
        log: &mut Journal,
    ) -> Result<()> {
        ensure!(actions.len() <= 12, "at most 12 actions");
        // Refuse the whole plan before any of it runs.
        let plan: Vec<_> = actions
            .iter()
            .map(|action| view.compile(action))
            .collect::<Result<_>>()?;
        let deadline = Instant::now() + PLAN_LIMIT;
        for (i, (action, calls)) in actions.iter().zip(plan).enumerate() {
            let n = i + 1;
            if Instant::now() >= deadline {
                log.fail(format!(
                    "Stopped before action {n}: 10-second plan deadline reached."
                ));
                break;
            }
            if action.uses_pixels() && stack(&self.on_screen().await?) != view.stack {
                log.fail(format!(
                    "Stopped before action {n}: windows changed since this picture."
                ));
                break;
            }
            log.begin(action);
            let mut done = None;
            for (tool, args) in calls {
                let reply = self.send_to_desktop(tool, args).await?;
                let data = structured(&reply).unwrap_or_default();
                if reply.is_error || !dispatched(true, &data) {
                    let code = reply.error_code.as_deref();
                    let receipt = failure_receipt(code, &Value::Null, &reply.text);
                    log.refuse(
                        code.unwrap_or("action_failed"),
                        Some(n),
                        format!("{n}. {} error: {receipt}", action.name()),
                    );
                    log.receipt(false);
                    return Ok(());
                }
                done = reply.action;
            }
            log.action(action, done.as_ref(), &Value::Null);
            log.receipt(true);
        }
        Ok(())
    }

    async fn send_to_desktop(&self, tool: &str, mut args: Value) -> Result<ToolResult> {
        let display = self
            .screen
            .as_ref()
            .and_then(|screen| screen.display.clone())
            .unwrap_or_else(|| "primary".into());
        args["target"] = json!({"kind":"desktop", "display_id":display});
        args["delivery_mode"] = json!("foreground");
        args["session"] = json!(SESSION);
        // Desktop input is foreground work whatever the app-mode delivery is.
        let driver = Driver {
            foreground: true,
            ..self.driver.clone()
        };
        debug_assert_eq!(driver.mode(), DesktopMode::Foreground);
        invoke(&driver, tool, args).await
    }

    async fn settle(&self, turn: &Turn) -> Result<()> {
        let limit = match (turn.wait_for, turn.wait_ms) {
            (None, 0) if turn.actions.is_empty() => return Ok(()),
            (None, 0) => SETTLE,
            (Some(_), 0) => Duration::from_millis(1500),
            (_, ms) => Duration::from_millis(ms),
        };
        if !matches!(turn.wait_for, Some(WaitFor::Window)) {
            tokio::time::sleep(limit).await;
            return Ok(());
        }
        let end = Instant::now() + limit;
        let before = stack(&self.on_screen().await?);
        while Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if stack(&self.on_screen().await?) != before {
                break;
            }
        }
        Ok(())
    }

    async fn show(
        &mut self,
        capture: super::camera::Capture,
        width: u32,
        log: &mut Journal,
    ) -> Result<()> {
        use cua_driver_core::image_utils::ScreenshotEncoding::{self, Jpeg, Png};
        let screen = self.screen.as_ref().context("no desktop selected")?;
        let read = async |encoding: ScreenshotEncoding| {
            let mut args = json!({"session":SESSION, "max_image_dimension":width});
            if let Some(display) = &screen.display {
                args["display_id"] = json!(display);
            }
            if let Jpeg { quality } = encoding {
                args["screenshot_format"] = json!("jpeg");
                args["screenshot_quality"] = json!(quality);
            }
            let (reply, image) = cua_driver_core::desktop_state::Dispatch::with_binary_screenshot(
                invoke(&self.driver, "get_desktop_state", args),
            )
            .await;
            let reply = reply?;
            ensure!(!reply.is_error, "desktop picture refused: {}", reply.text);
            Ok::<_, anyhow::Error>((structured(&reply)?, image, reply.images))
        };
        let (data, image, images) = read(capture.encoding).await?;
        let mut shown = super::frame::encoded(image, images, &data)?;
        let mut data = data;
        if shown.bytes.len().div_ceil(3) * 4 > super::MAX_FRAME_BYTES && capture.encoding == Png {
            // A busy desktop can be too large as a PNG.
            let (smaller, image, images) = read(Jpeg { quality: 85 }).await?;
            shown = super::frame::encoded(image, images, &smaller)?;
            data = smaller;
        }
        ensure!(
            shown.bytes.len().div_ceil(3) * 4 <= super::MAX_FRAME_BYTES,
            "oversized picture. Pass a smaller max_width"
        );
        let size = data["screenshot_width"]
            .as_u64()
            .zip(data["screenshot_height"].as_u64())
            .context("desktop picture has no size")?;
        let windows = self.on_screen().await?;
        self.views += 1;
        let id = self.views;
        let display = data["display"].as_str().unwrap_or("primary");
        log.push(format!(
            "Current view {id} · desktop (display {display}) {}x{}\n{}",
            size.0,
            size.1,
            describe(&windows)
        ));
        log.image(shown);
        if let Some(screen) = &mut self.screen {
            screen.view = Some(View {
                id,
                size,
                stack: stack(&windows),
            });
        }
        Ok(())
    }
}

/// The `apps` view of a selection, for its listing.
pub(super) fn selection(live: &Live) -> String {
    match (&live.screen, live.selected()) {
        (Some(screen), _) => format!(
            "desktop (display {})",
            screen.display.as_deref().unwrap_or("primary")
        ),
        (None, Some(pid)) => pid.to_string(),
        (None, None) => "none".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view() -> View {
        View {
            id: 3,
            size: (100, 60),
            stack: Value::Null,
        }
    }

    fn action(value: Value) -> Action {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn points_go_to_the_core_as_written() {
        for (given, expected) in [
            (json!({"click":[3,4]}), json!([["click",{"x":3,"y":4}]])),
            (
                json!({"double_click":{"point":[3,4]}}),
                json!([["click",{"x":3,"y":4,"count":2}]]),
            ),
            (
                json!({"right_click":[3,4]}),
                json!([["click",{"x":3,"y":4,"button":"right"}]]),
            ),
            (
                json!({"drag":[1,2,99,59]}),
                json!([["drag",{"from_x":1,"from_y":2,"to_x":99,"to_y":59}]]),
            ),
            (
                json!({"type":{"point":[3,4],"value":"Ada"}}),
                json!([["click",{"x":3,"y":4}],["type_text",{"text":"Ada"}]]),
            ),
            (
                json!({"key":"enter"}),
                json!([["press_key",{"key":"enter"}]]),
            ),
        ] {
            let calls: Value = view()
                .compile(&action(given.clone()))
                .unwrap()
                .into_iter()
                .map(|(tool, args)| json!([tool, args]))
                .collect();
            assert_eq!(calls, expected, "{given}");
        }
    }

    #[test]
    fn rows_names_menus_and_points_off_the_picture_are_refused() {
        for given in [
            json!({"click":0}),
            json!({"click":"Save"}),
            json!({"click":[100,0]}),
            json!({"drag":[1,2,3,60]}),
            json!({"set":{"row":0,"value":"x"}}),
            json!({"menu":["File","Save"]}),
            json!({"expect":"Saved"}),
            json!({"scroll":[1,2,"north",1]}),
        ] {
            assert!(view().compile(&action(given.clone())).is_err(), "{given}");
        }
    }

    #[test]
    fn displays_name_what_can_be_selected() {
        let monitors = json!({"width":1728,"height":1117,"scale_factor":2.0,"monitors":[
            {"display_id":"built-in","width":1728,"height":1117,"scale":2.0,"primary":true,"powered":true},
            {"display_id":"agent","width":1280,"height":800,"scale":1.0,"primary":false,"powered":true},
            {"display_id":"asleep","width":null,"height":null,"scale":1.0,"primary":false,"powered":false}
        ]});
        assert_eq!(
            displays(&monitors),
            [
                json!({"id":"built-in","width":1728,"height":1117,"scale":2.0,"primary":true}),
                json!({"id":"agent","width":1280,"height":800,"scale":1.0,"primary":false})
            ]
        );
        assert_eq!(
            displays(&json!({"width":800,"height":600,"scale_factor":1.0})),
            [json!({"id":"primary","width":800,"height":600,"scale":1.0,"primary":true})]
        );
    }

    #[test]
    fn a_picture_expires_when_the_stack_changes_and_not_with_a_title() {
        let windows = |title: &str, z: i64, x: i64| {
            json!({"windows":[
                {"window_id":1,"pid":5,"title":title,"z_index":z,"bounds":{"x":x}},
                {"window_id":2,"pid":6,"title":"B","z_index":2,"bounds":{"x":0}}
            ]})
        };
        let before = stack(&windows("A", 1, 0));
        assert_eq!(stack(&windows("A *", 1, 0)), before);
        assert_ne!(stack(&windows("A", 3, 0)), before, "raised");
        assert_ne!(stack(&windows("A", 1, 9)), before, "moved");
    }
}
