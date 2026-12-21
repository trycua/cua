// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Native targets have two lifetimes. Names go through the registry's
//! current selector lookup. Rows and coordinates are capabilities of a
//! particular actor view and must still match it just before dispatch.

use super::*;
use crate::live::{
    dispatched, failure_receipt, needs_edit_review, os, program::Control, stable, FrameCheck, View,
};
use cua_driver_contract::ActionEffect;
use cua_driver_core::batch_tools::locate::query_rows;
use tokio::time::Instant;

pub(super) fn launch_args(name: &str, opts: &Value) -> Result<Value> {
    ensure!(!name.trim().is_empty(), "expected an app name");
    let mut launch = json!({"name":name});
    if let Some(urls) = opts.get("urls") {
        let entries = urls.as_array().context("expected an array of URLs")?;
        for entry in entries {
            let url = string(entry)?;
            ensure!(
                url.split_once(':').is_some_and(|(scheme, _)| {
                    scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                        && scheme
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
                }),
                "expected an absolute URL"
            );
        }
        // On Linux the urls-only route invokes xdg-open instead of the
        // requested app and yields no PID. Supply each URL as one argument
        // to launch_app so its normal launch checks and PID tracking apply.
        let key = if cfg!(target_os = "linux") {
            "additional_arguments"
        } else {
            "urls"
        };
        launch[key] = urls.clone();
    }
    Ok(launch)
}

fn app_key(name: &str) -> String {
    name.trim().to_lowercase().replace('-', " ")
}

fn locator(t: &Value) -> Result<Value> {
    ensure!(t.is_object(), "expected a native row, [x,y] or locator");
    let mut selector = json!({});
    for key in ["role", "name", "nth"] {
        if let Some(value) = t.get(key) {
            selector[key] = value.clone()
        }
    }
    if let Some(text) = t.get("text") {
        ensure!(
            t.get("name").is_none(),
            "use name or text for a native action"
        );
        selector["name"] = text.clone();
    }
    ensure!(
        ["role", "name"]
            .iter()
            .any(|k| selector[k].as_str().is_some_and(|s| !s.trim().is_empty())),
        "a native locator needs a role or name"
    );
    Ok(selector)
}

fn key_step(combo: &str, mut target: Value) -> Result<Value> {
    let keys: Vec<_> = combo
        .split('+')
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    ensure!(
        keys.iter().all(|s| !s.is_empty()),
        "expected a key or combo like Ctrl+L"
    );
    if keys.len() == 1 {
        target["key"] = json!(keys[0]);
        Ok(json!({"press_key":target}))
    } else {
        target["keys"] = json!(keys);
        Ok(json!({"hotkey":target}))
    }
}

pub(super) fn amount(dir: &Value, value: &Value) -> Result<u64> {
    ensure!(
        matches!(dir.as_str(), Some("up" | "down" | "left" | "right")),
        "expected up, down, left or right"
    );
    if value.is_null() {
        return Ok(3);
    }
    value
        .as_u64()
        .filter(|n| (1..=50).contains(n))
        .context("amount must be 1 to 50")
}

impl Host<'_> {
    pub(super) async fn apps(&self) -> Result<Value> {
        let apps = self.live.visible().await?;
        let mut apps = apps.iter().collect::<Vec<_>>();
        apps.sort_by(|a, b| b.1.front.0.cmp(&a.1.front.0).then(a.0.cmp(b.0)));
        let mut result = Vec::with_capacity(apps.len());
        let browsers = self.desktop.lists("get_browser_state");
        for (&pid, app) in apps {
            let front = app.front_window();
            let mut item = json!({
                "pid":pid, "name":app.name, "window_id":front.map(|w| w.1),
                "windows":app.windows.iter().map(|(_,id,title)|json!({
                    "window_id":id,"title":title,"front":front.map(|w| w.1==*id)
                })).collect::<Vec<_>>()
            });
            if browsers {
                if let Some(class) = os::browser(pid).await {
                    let selected = self
                        .active
                        .map(|i| &self.handles[i])
                        .or(self.live.selected.as_ref());
                    let attached = selected.is_some_and(|w| {
                        w.target.pid == pid
                            && w.browser.is_some()
                            && w.target.verify().is_ok()
                            && front.is_some_and(|f| f.1 == w.id)
                    });
                    item["browser"] = browser::hint(&class, front.map(|w| w.2.as_str()), attached);
                }
            }
            result.push(item);
        }
        Ok(Value::Array(result))
    }

    pub(super) async fn resolve(&self, reference: &Value) -> Result<Window> {
        ensure!(
            reference.is_null()
                || reference.is_u64()
                || reference.is_string()
                || reference.is_object(),
            "expected name, pid, or window reference"
        );
        let pid = reference
            .get("pid")
            .or_else(|| reference.is_number().then_some(reference));
        let id = reference.get("window_id");
        let title = reference
            .get("title")
            .map(string)
            .transpose()?
            .map(str::to_lowercase);
        ensure!(
            !reference.is_object() || id.is_some() || pid.is_some() || title.is_some(),
            "empty window reference"
        );
        let name = reference.as_str().map(app_key);
        ensure!(
            name.as_ref().is_none_or(|n| !n.is_empty()),
            "expected a nonempty app name"
        );
        let apps = self.live.visible().await?;
        let exact = name
            .as_ref()
            .is_some_and(|n| apps.values().any(|a| app_key(&a.name) == *n));
        let mut matches = Vec::new();
        for (p, app) in apps {
            if pid.is_some_and(|v| *v != p) {
                continue;
            }
            if let Some(name) = &name {
                let app_name = app_key(&app.name);
                if !(if exact {
                    app_name == *name
                } else {
                    app_name.contains(name)
                }) {
                    continue;
                }
            }
            for (rank, window, name) in app.windows {
                if id.is_some_and(|v| *v != window)
                    || title
                        .as_ref()
                        .is_some_and(|t| !name.to_lowercase().contains(t))
                {
                    continue;
                }
                matches.push((rank, window, name, p));
            }
        }
        // A PID/name lookup in a view-bound script must not silently
        // rebind the caller's row to a newly frontmost modal.
        if self.view.is_some() && id.is_none() && title.is_none() && !reference.is_null() {
            if let Some(old) = self
                .active
                .map(|i| &self.handles[i])
                .or(self.live.selected.as_ref())
            {
                if !matches.is_empty() && matches.iter().all(|m| m.3 == old.target.pid) {
                    old.target.verify()?;
                    return Ok(old.clone());
                }
            }
        }
        let first = matches
            .first()
            .context("no matching window, use cua.apps()")?;
        if matches.len() > 1 {
            ensure!(
                reference.is_null() || (title.is_none() && matches.iter().all(|m| m.3 == first.3)),
                "ambiguous window, pass {{pid,window_id}} from cua.apps()"
            );
            ensure!(
                matches.iter().all(|m| m.0.is_some()),
                "unknown window order, pass window_id"
            );
            matches.sort_by_key(|m| std::cmp::Reverse(m.0));
            ensure!(
                matches[0].0 != matches[1].0,
                "ambiguous window order, pass window_id"
            );
        }
        let (_, id, title, pid) = matches.remove(0);
        Ok(Window {
            target: Arc::new(target::Target::select(pid)?),
            id,
            title,
            epoch: None,
            browser: None,
        })
    }

    pub(super) async fn launched(&self, pid: u64) -> Result<Window> {
        for delay in [0, 250, 500, 1000, 2000] {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            if self
                .live
                .visible()
                .await?
                .contains_key(&u32::try_from(pid)?)
            {
                return self.resolve(&json!(pid)).await;
            }
        }
        bail!("launched pid {pid}, no window yet. Check cua.apps() before retrying")
    }

    fn view(&self, i: usize) -> Result<&View> {
        let w = &self.handles[i];
        self.live
            .ready()
            .filter(|(v, c)| {
                !c.ended()
                    && v.pid == w.target.pid
                    && v.window == w.id
                    && w.epoch == Some(v.id)
                    && self.view == w.epoch
            })
            .map(|(v, _)| v)
            .context("row or pixel requires the current view. Pass view beside script, or take a native snapshot first.")
    }

    async fn pixels(&mut self, i: usize) -> Result<()> {
        self.view(i)?
            .pixels
            .context("need a native snapshot with an image")?;
        let State::Ready(ready) = &mut self.live.state else {
            unreachable!()
        };
        ready.1.verify_pixels(FrameCheck::Anchor).await
    }

    async fn input_target(&mut self, i: usize, t: &Value) -> Result<Value> {
        if t.is_object() {
            return locator(t);
        }
        if t.is_array() {
            let point = serde_json::from_value(t.clone()).context("expected [x,y]")?;
            let view = self.view(i)?;
            ensure!(
                view.pixels.is_some(),
                "pixels need snapshot({{image:true, native:true}})"
            );
            let target = view.target(&Control::Pixel(point))?;
            self.pixels(i).await?;
            return Ok(target);
        }
        let index = t
            .as_u64()
            .and_then(|n| n.try_into().ok())
            .context("expected row, [x,y] or locator. DOM refs require attach()")?;
        let view = self.view(i)?;
        self.live.check_row(view, index).await?;
        view.target(&Control::Row(index))
    }

    // Drag and hover accept pixels only at the SDK boundary. Resolve
    // accessible controls in a separate lookup, without replacing the
    // action frame. No desktop-coordinate fallback for missing geometry.
    async fn points(&mut self, i: usize, targets: &[Value]) -> Result<Vec<[u32; 2]>> {
        if targets.iter().all(Value::is_object) {
            self.observe(
                i,
                Options {
                    native: true,
                    image: Some(true),
                    ..Options::default()
                },
            )
            .await?;
            self.observation = None;
        }
        let view = self.view(i)?;
        let mut data = Value::Null;
        if targets.iter().any(|v| !v.is_array()) {
            let mut args = json!({"pid":view.pid,"window_id":view.window,"session":"live-lookup","tree_format":"elements","include_screenshot":true});
            self.live
                .ready()
                .unwrap()
                .1
                .settings
                .apply(&mut args, false);
            data = structured(&checked(
                call(self.driver(), "get_window_state", args).await?,
            )?)?;
            crate::live::check_surface(view.window, &data, self.driver().foreground)?;
            ensure!(
                data["pid"] == view.pid
                    && data["window_id"] == view.window
                    && data["screenshot_frame_valid"] == true
                    && data["screenshot_width"]
                        .as_u64()
                        .zip(data["screenshot_height"].as_u64())
                        == view.pixels,
                "lookup frame changed"
            );
        }
        let mut points = Vec::new();
        for t in targets {
            let xy = if t.is_array() {
                serde_json::from_value(t.clone()).context("expected [x,y]")?
            } else {
                let elements = data["elements"]
                    .as_array()
                    .context("no accessibility bounds")?;
                let found = if let Some(n) = t.as_u64() {
                    view.check_row(u32::try_from(n)?, &data)?;
                    elements
                        .iter()
                        .filter(|e| e["element_index"] == n)
                        .cloned()
                        .collect()
                } else {
                    query_rows(elements, "", &locator(t)?).map_err(anyhow::Error::msg)?
                };
                let [element] = found.as_slice() else {
                    bail!("expected exactly one control, got {}", found.len())
                };
                let f = &element["screenshot_frame"];
                let center = |k: &str, d: &str| -> Result<u32> {
                    let v = f[k].as_f64().context("no control bounds, use [x,y]")?
                        + f[d]
                            .as_f64()
                            .filter(|n| *n > 0.0)
                            .context("no control size")?
                            / 2.0;
                    ensure!(v >= 0.0, "control off screen");
                    Ok(v.floor() as u32)
                };
                [center("x", "w")?, center("y", "h")?]
            };
            view.frame(xy)?;
            points.push(xy);
        }
        self.pixels(i).await?;
        Ok(points)
    }

    pub(super) async fn settle_edit(&mut self) -> Result<()> {
        if let Some(end) = self
            .edit_deadline
            .take()
            .filter(|end| *end > Instant::now())
        {
            let window = self.handles[self.active.context("missing window")?].id;
            // A script may have edited by name before its first snapshot.
            // Listen for a delayed dialog even without an open camera.
            self.live
                .wait(
                    None,
                    window,
                    crate::live::program::WaitFor::Window,
                    end,
                    self.log,
                )
                .await?;
        }
        Ok(())
    }

    async fn guard(&mut self, id: u64) -> Result<()> {
        let now = self.live.windows(self.log).await?;
        ensure!(now.contains_key(&id), "window closed");
        if !self.live.windows.is_empty() {
            ensure!(
                stable(&self.live.windows, &now, id),
                "window changed, take a native snapshot"
            );
        }
        if let Some((_, camera)) = self.live.ready() {
            ensure!(
                !camera.ended() && camera.fault().is_none(),
                "window stream ended, take a native snapshot"
            );
        }
        self.live.windows = now;
        Ok(())
    }

    async fn send(&mut self, id: u64, step: Value) -> Result<()> {
        self.guard(id).await?;
        let direct = step.get("invoke_menu").is_some();
        let session = if step
            .as_object()
            .and_then(|s| s.values().next())
            .is_some_and(|a| a.get("role").is_some() || a.get("name").is_some())
        {
            "live-lookup"
        } else {
            "live-actor"
        };
        #[cfg(target_os = "windows")]
        let anchor = match (step["click"]["x"].as_u64(), step["click"]["y"].as_u64()) {
            (Some(x), Some(y)) => Some(
                self.view(self.active.context("missing active window")?)?
                    .click_anchor([x.try_into()?, y.try_into()?])?,
            ),
            _ => None,
        };
        let edit = step.get("set_value").is_some() || step.get("type_text").is_some();
        let started = Instant::now();
        let dispatch = self.live.dispatch(id, session, step);
        #[cfg(target_os = "windows")]
        let dispatch = platform_windows::input::mouse::ClickAnchor::scope(anchor, dispatch);
        let (result, step_result) = cua_driver_core::window_observation::with_observer(
            cua_driver_core::batch_tools::with_step_result(dispatch),
        )
        .await;
        let result = result?;
        let data = structured(&result).unwrap_or_default();
        let outcome = result.action.as_ref().or(step_result.as_ref());
        if result.is_error
            || !dispatched(direct, &data)
            || matches!(
                outcome.map(|r| r.effect),
                Some(ActionEffect::Refused | ActionEffect::Partial)
            )
        {
            bail!(
                "{}",
                failure_receipt(
                    result.error_code.as_deref(),
                    &data["steps"][0],
                    &result.text
                )
            )
        }
        if edit {
            self.edit_deadline = Some(started + os::edit_window_wait());
        }
        ensure!(
            !needs_edit_review(&data, outcome.map(|r| r.effect)),
            "set unconfirmed. Inspect the field before retrying. For Chromium/Electron use type(text, target, {{replace:true}}) or an approved attach()."
        );
        Ok(())
    }

    async fn focus(&mut self, id: u64) -> Result<()> {
        ensure!(self.driver().foreground, "focus requires --foreground");
        ensure!(
            self.desktop.lists("bring_to_front"),
            "focus is not enabled by the host"
        );
        self.guard(id).await?;
        self.live.focus_window(id).await?;
        self.guard(id).await?;
        Ok(())
    }

    pub(super) async fn native_input(
        &mut self,
        i: usize,
        op: &str,
        args: &[Value],
    ) -> Result<Value> {
        let id = self.handles[i].id;
        let pid = self.driver().target.pid;
        let a = arg(args, 0);
        let b = arg(args, 1);
        let c = arg(args, 2);
        self.visual = matches!(op, "drag" | "hover" | "scroll" | "resize")
            || a.is_array() && op == "click"
            || b.is_array() && matches!(op, "type" | "key");
        if op == "click" {
            self.settle_edit().await?;
        }
        let step = match op {
            "focus" => {
                self.focus(id).await?;
                return Ok(Value::Null);
            }
            "resize" => {
                self.guard(id).await?;
                let bounds = &self.live.windows[&id]["bounds"];
                let args = json!({"pid":pid,"window_id":id,"x":bounds["x"],"y":bounds["y"],"width":a,"height":b});
                checked(call(self.driver(), "set_window_frame", args).await?)?;
                self.live.stop().await;
                self.live.state = State::Idle;
                self.view = None;
                return Ok(Value::Null);
            }
            "close" => key_step(
                if cfg!(target_os = "macos") {
                    "cmd+w"
                } else {
                    "alt+f4"
                },
                json!({}),
            )?,
            "menu" => {
                ensure!(self.live.menus(), "native menu delivery unavailable");
                json!({"invoke_menu":{"path":a}})
            }
            "zoom" => {
                let [x1, y1, x2, y2]: [u32; 4] =
                    serde_json::from_value(a.clone()).context("expected [x1,y1,x2,y2]")?;
                ensure!(x2 > x1 && y2 > y1, "empty zoom rectangle");
                self.view(i)?.frame([x2 - 1, y2 - 1])?;
                self.pixels(i).await?;
                self.guard(id).await?;
                let args = json!({"pid":pid,"window_id":id,"session":"live-actor","x1":x1,"y1":y1,"x2":x2,"y2":y2});
                let reply = checked(call(self.driver(), "zoom", args).await?)?;
                let [image] = reply.images.as_slice() else {
                    bail!("no zoom image")
                };
                ensure!(
                    image.data_base64.len() <= crate::live::MAX_FRAME_BYTES,
                    "oversized zoom image"
                );
                self.extra = Some(
                    json!({"type":"image","mimeType":image.mime_type,"data":image.data_base64}),
                );
                return Ok(Value::Null);
            }
            "drag" => {
                let points = self.points(i, args).await?;
                let [x, y] = points[0];
                let [u, v] = points[1];
                json!({"drag":{"from_x":x,"from_y":y,"to_x":u,"to_y":v}})
            }
            "hover" => {
                let point = self.points(i, args).await?[0];
                if os::HOVER_ACTIVATES && self.driver().foreground {
                    self.focus(id).await?;
                    if let State::Ready(pair) = &mut self.live.state {
                        pair.1.verify_pixels(FrameCheck::Surface).await?;
                    }
                }
                let desktop = if self.driver().foreground {
                    Some(serde_json::from_value(structured(&checked(
                        call(self.driver(), "get_screen_size", json!({})).await?,
                    )?)?)?)
                } else {
                    None
                };
                json!({"move_cursor":self.view(i)?.hover(point, desktop.as_ref())?})
            }
            "type" | "key" => {
                let text = string(a)?;
                let mut target = if b.is_null() {
                    json!({})
                } else {
                    self.input_target(i, b).await?
                };
                if op == "key" {
                    key_step(text, target)?
                } else {
                    ensure!(
                        !text.is_empty(),
                        "expected nonempty text, use set to clear a field"
                    );
                    if c["replace"] == true {
                        self.send(id, key_step(&format!("{}+a", os::PRIMARY), target)?)
                            .await?;
                        target = json!({});
                    }
                    target["text"] = json!(text);
                    json!({"type_text":target})
                }
            }
            "set" => {
                ensure!(!a.is_array(), "set requires a control, use type for pixels");
                let mut target = self.input_target(i, a).await?;
                target["value"] = json!(string(b)?);
                json!({"set_value":target})
            }
            "scroll" => {
                let mut target = self.input_target(i, a).await?;
                target["direction"] = b.clone();
                target["amount"] = json!(amount(b, c)?);
                json!({"scroll":target})
            }
            "click" => {
                let mut target = self.input_target(i, a).await?;
                cua_driver_core::browser::ScriptInput::click(b)?;
                for (from, to) in [
                    ("button", "button"),
                    ("count", "count"),
                    ("modifiers", "modifier"),
                ] {
                    if let Some(v) = b.get(from) {
                        target[to] = v.clone()
                    }
                }
                json!({"click":target})
            }
            _ => bail!("unsupported native operation {op}"),
        };
        let result = self.send(id, step).await;
        if op == "close" {
            if let Err(error) = result {
                // The SDK call still discards any reply after loss of process
                // identity. Only an independently proven exit satisfies close.
                // Give the child reaper a moment to collect a dying process.
                let target = &self.driver().target;
                if target.verify().is_ok() {
                    return Err(error);
                }
                for delay in [20, 40, 80, 160] {
                    if target.exited() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                if !target.exited() {
                    return Err(error);
                }
                self.log
                    .push("The process exited during close. No dispatch receipt was available.");
            }
            self.view = None;
            if self.driver().target.exited() || self.live.windows(self.log).await?.is_empty() {
                self.live.stop().await;
                self.active = None;
            }
            return Ok(Value::Null);
        }
        result?;
        if op == "type" && c["submit"] == true {
            self.send(id, key_step("enter", json!({}))?).await?;
        }
        Ok(Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_keeps_urls_bound_to_the_named_app() {
        let urls = json!(["https://example.test/a?b=c", "file:///a%20b"]);
        let args = launch_args("App", &json!({"urls":urls})).unwrap();
        assert_eq!(args["name"], "App");
        let key = if cfg!(target_os = "linux") {
            "additional_arguments"
        } else {
            "urls"
        };
        assert_eq!(args[key], urls);
        assert_eq!(
            launch_args("App", &Value::Null).unwrap(),
            json!({"name":"App"})
        );
        assert!(launch_args("", &Value::Null).is_err());
        for invalid in [
            json!("url"),
            json!([42]),
            json!(["--flag"]),
            json!(["-x:y"]),
        ] {
            assert!(launch_args("App", &json!({"urls":invalid})).is_err());
        }
    }

    #[test]
    fn app_names_accept_hyphenated_desktop_names() {
        assert_eq!(app_key("Google-chrome"), app_key("Google Chrome"));
        assert_ne!(app_key("Other Chrome"), app_key("Google Chrome"));
    }

    #[test]
    fn named_inputs_never_forward_scope_delivery_or_tokens() {
        let args = locator(
            &json!({"native":true,"name":"Entry","role":"textbox","nth":0,
            "element_token":"old:1","delivery_mode":"foreground","pid":9,"scope":"desktop"}),
        )
        .unwrap();
        assert_eq!(args, json!({"name":"Entry","role":"textbox","nth":0}));
        assert_eq!(
            key_step("Ctrl + A", args.clone()).unwrap()["hotkey"]["keys"],
            json!(["ctrl", "a"])
        );
        assert_eq!(key_step("Tab", args).unwrap()["press_key"]["key"], "tab");
        assert!(key_step("Ctrl+", json!({})).is_err());
        assert!(locator(&json!({"nth":1})).is_err());
        assert!(locator(&json!([1, 2])).is_err());
        assert!(amount(&json!("down"), &json!(51)).is_err());
        assert!(amount(&json!("south"), &Value::Null).is_err());
    }
}
