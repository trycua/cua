// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `apps` on the desktop surface: list the apps with visible windows,
//! launch one, or select the process `computer` acts on. Selection uses the
//! session's own delivery and policy, and discards the old app's view,
//! watch and preview (`models/live_select.tla`, `Select`).

use super::{call, desktop, invoke, os, structured, transport::Desktop, Driver, Live};
use anyhow::{ensure, Context, Result};
use cua_driver_core::os::launched_process_running;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Duration;

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Request {
    select: Option<Select>,
    display: Option<String>,
    launch: Option<String>,
    urls: Vec<String>,
    focus: bool,
}

#[derive(Deserialize, Debug, PartialEq)]
#[serde(
    untagged,
    expecting = r#"select needs a PID from apps, or "desktop" for the whole display"#
)]
enum Select {
    App(u32),
    Desktop(Whole),
}

#[derive(Deserialize, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Whole {
    Desktop,
}

pub fn tool(launch: bool, browser: bool) -> Value {
    let mut properties = json!({
        "select":{"type":["integer","string"],"description":"PID to select for computer, or \"desktop\" for a whole display."},
        "display":{"type":"string","minLength":1,"description":"Display ID from the list, with select desktop. Default: the primary one."},
        "focus":{"type":"boolean","description":"Bring selection to front with host permission."}
    });
    if launch {
        properties["launch"] = json!({"type":"string","minLength":1,
            "description":"Launch and select by name."});
        properties["urls"] = json!({"type":"array","maxItems":20,"items":{"type":"string","minLength":1},
            "description":"Open these with launch, or alone in the default browser."});
    }
    let description = if browser {
        "{} lists apps, windows, displays, available defaults and browser.cdp status. Select a PID for computer, or \"desktop\" to see and point at a whole display. Selection resets the view."
    } else {
        "{} lists apps, windows, displays and available defaults. Select a PID for computer, or \"desktop\" for a whole display. Selection resets the view."
    };
    json!({
        "name":"apps",
        "description":description,
        "inputSchema":{"type":"object","additionalProperties":false,"properties":properties}
    })
}

pub(super) type Entry = (Option<i64>, u64, String);

pub(super) struct App {
    pub name: String,
    // Every window is on another macOS Space.
    pub(super) other_space: bool,
    pub windows: Vec<Entry>,
    // The frontmost window's stacking rank and title.
    pub front: (i64, String),
}

impl App {
    // Do not turn enumeration order into input authority. A lone window
    // needs no ranking. For multiple windows require a complete stack.
    pub(super) fn front_window(&self) -> Option<&Entry> {
        if let [only] = self.windows.as_slice() {
            return Some(only);
        }
        let mut stack = BTreeMap::new();
        for window in &self.windows {
            if stack.insert(window.0?, window).is_some() {
                return None;
            }
        }
        stack.last_key_value().map(|(_, w)| *w)
    }
}

/// The ordinary windows a session can use, by process: those on screen or,
/// for an app with none there, those open on another macOS Space. `apps` and
/// `computer` both use this, so an app that can be selected can be observed
/// (#10314). A minimized or hidden window is not usable.
pub(super) fn usable(data: &Value) -> Result<BTreeMap<u32, Vec<&Value>>> {
    let mut apps = BTreeMap::<u32, Vec<&Value>>::new();
    for w in data["windows"].as_array().context("invalid window list")? {
        let Some(pid) = w["pid"].as_u64().and_then(|pid| u32::try_from(pid).ok()) else {
            continue;
        };
        if pid != 0
            && pid != std::process::id()
            && (on_screen(w) || on_other_space(w))
            && w["window_id"].as_u64().unwrap_or(0) != 0
            && !super::auxiliary_window(w)
        {
            apps.entry(pid).or_default().push(w);
        }
    }
    for windows in apps.values_mut() {
        if windows.iter().any(|w| on_screen(w)) {
            windows.retain(|w| on_screen(w));
        }
    }
    Ok(apps)
}

fn on_screen(w: &Value) -> bool {
    w["is_on_screen"] != false
}

// A window that is ordered out is on no Space at all.
fn on_other_space(w: &Value) -> bool {
    w["on_current_space"] == false && w["space_ids"].as_array().is_some_and(|ids| !ids.is_empty())
}

/// Apps with at least one usable window, by process.
fn visible(data: &Value) -> Result<BTreeMap<u32, App>> {
    let apps = usable(data)?.into_iter().map(|(pid, windows)| {
        let mut app = App {
            name: windows[0]["app_name"].as_str().unwrap_or_default().into(),
            other_space: !on_screen(windows[0]),
            windows: Vec::new(),
            front: (i64::MIN, String::new()),
        };
        for w in windows {
            let rank = w["z_index"].as_i64();
            let title = w["title"].as_str().unwrap_or_default();
            app.windows
                .push((rank, w["window_id"].as_u64().unwrap_or(0), title.to_owned()));
            let rank = rank.unwrap_or(i64::MIN);
            if app.windows.len() == 1 || rank > app.front.0 {
                app.front = (rank, title.chars().take(80).collect());
            }
        }
        (pid, app)
    });
    Ok(apps.collect())
}

const FOCUS_DISABLED: &str = "Window focus is disabled. The host can start cua-driver mcp with --allow-foreground for focus only or --foreground for foreground input.";

impl Driver {
    pub(super) fn check_focus(&self, desktop: &Desktop) -> Result<(), &'static str> {
        if !self.allow_focus {
            return Err(FOCUS_DISABLED);
        }
        if !desktop.lists("bring_to_front") {
            return Err("Focus is not enabled by host policy. The host must allow bring_to_front.");
        }
        Ok(())
    }

    /// The window list for `pid`. Windows on another Space need a slower
    /// read, so only an app with nothing on screen gets one.
    pub(super) async fn windows_of(&self, pid: u32) -> Result<Value> {
        let mut on_screen_only = true;
        loop {
            let args = json!({"pid":pid,"on_screen_only":on_screen_only});
            let reply = invoke(self, "list_windows", args).await?;
            ensure!(!reply.is_error, "window discovery failed: {}", reply.text);
            let data = structured(&reply)?;
            if !on_screen_only || !os::SPACES || usable(&data)?.contains_key(&pid) {
                return Ok(data);
            }
            on_screen_only = false;
        }
    }

    // Ask the registry to activate this exact window. A focus request
    // never grants permission or changes how native input is delivered.
    pub(super) async fn focus_window(&self, id: u64) -> Result<()> {
        ensure!(self.allow_focus, FOCUS_DISABLED);
        let pid = self.target.pid;
        let result = call(self, "bring_to_front", json!({"pid":pid,"window_id":id})).await?;
        ensure!(!result.is_error, "focus refused: {}", result.text);
        ensure!(
            os::activation_verified(&structured(&result)?, pid, id),
            "could not verify activation of this window"
        );
        Ok(())
    }
}

impl Live {
    pub(super) async fn visible(&self) -> Result<BTreeMap<u32, App>> {
        let reply = invoke(&self.driver, "list_windows", json!({"on_screen_only":true})).await?;
        ensure!(!reply.is_error, "window discovery failed: {}", reply.text);
        visible(&structured(&reply)?)
    }

    pub(super) fn selected(&self) -> Option<u32> {
        let usable = !matches!(self.state, super::State::Stopped);
        (usable && self.driver.target.verify().is_ok()).then_some(self.driver.target.pid)
    }

    /// Apps with usable windows on screen plus, on platforms with Spaces, apps
    /// whose windows live only on another Space. Shared by `apps` and `browser`
    /// so `browser` never rejects a window `apps` just advertised.
    pub(super) async fn listed(&self) -> Result<BTreeMap<u32, App>> {
        let mut apps = self.visible().await?;
        if os::SPACES {
            let reply = invoke(&self.driver, "list_windows", json!({})).await?;
            ensure!(!reply.is_error, "window discovery failed: {}", reply.text);
            for (pid, app) in visible(&structured(&reply)?)? {
                apps.entry(pid).or_insert(app);
            }
        }
        Ok(apps)
    }

    async fn list(&self, desktop: &Desktop) -> Result<(String, Value)> {
        let apps = self.listed().await?;
        let mut rows: Vec<_> = apps.iter().collect();
        rows.sort_by(|a, b| b.1.front.0.cmp(&a.1.front.0).then(a.0.cmp(b.0)));
        let mut visible = Vec::new();
        let mut hint = "";
        let mut spaces = "";
        for (&pid, app) in rows.into_iter().take(50) {
            let front = app.front_window().map(|w| w.1);
            let windows: Vec<_> = app
                .windows
                .iter()
                .map(|(_, id, title)| {
                    json!({
                        "window_id":id, "title":title.chars().take(80).collect::<String>(),
                        "front":front.map(|f| f == *id)
                    })
                })
                .collect();
            let mut row = json!({"pid":pid,"app":app.name,"windows":windows,
                "window_id":front,"title":app.front.1});
            if app.other_space {
                row["other_space"] = json!(true);
                spaces = " other_space apps have windows only on another Space. Select one to use it there; its picture can be out of date.";
            }
            if let Some(access) = &desktop.browser {
                if let Some((class, profile)) = os::browser_info(pid).await {
                    row["browser"] = self
                        .browser_hint(access, &class, profile.as_deref(), pid, front, &app.front.1)
                        .await;
                    hint = if access.can_launch_isolated() {
                        " Use browser for cdp=attached. For endpoint_required the app must already expose CDP, and the user's own profile needs profile:\"existing\". Use browser({\"profile\":\"isolated\"}) for a fresh browser, or otherwise use computer."
                    } else {
                        " Use browser for cdp=attached. For endpoint_required the app must already expose CDP, and the user's own profile needs profile:\"existing\". Otherwise use computer."
                    };
                }
            }
            visible.push(row);
        }
        let mut message = format!(
            "Apps with visible windows, frontmost first: {}. Selected: {}. Select one with {{\"select\":PID}}.{hint}{spaces}",
            json!(visible),
            desktop::selection(self)
        );
        // A headless session has no display, and its apps are still listed.
        let displays = self.displays().await.unwrap_or_default();
        if !displays.is_empty() {
            message.push_str(&format!(
                "\ndisplays: {}. Select a whole display with {{\"select\":\"desktop\"}}.",
                json!(displays)
            ));
        }
        // Window access does not grant inventory access. Use this transport's
        // own session, and leave the window list usable if discovery is denied.
        let defaults = self.defaults(desktop).await.unwrap_or_default();
        append_defaults(&mut message, &defaults);
        let data = json!({"apps":visible, "displays":displays,
            "selected":desktop::selection(self), "default_apps":defaults});
        Ok((message, data))
    }

    async fn defaults(&self, desktop: &Desktop) -> Option<Value> {
        if !desktop.lists("list_apps") {
            return None;
        }
        let reply = invoke(&self.driver, "list_apps", json!({"defaults_only":true}))
            .await
            .ok()?;
        if reply.is_error {
            return None;
        }
        structured(&reply)
            .ok()?
            .get_mut("default_apps")
            .map(Value::take)
    }

    async fn select(&mut self, pid: u32, focus: bool) -> Result<String> {
        ensure!(pid != std::process::id(), "cannot select the driver itself");
        let apps = visible(&self.driver.windows_of(pid).await?)?;
        let app = apps
            .get(&pid)
            .context("no visible window for that process. Call apps to list apps")?;
        let name = app.name.clone();
        let window = if focus {
            Some(
                app.front_window()
                    .context("ambiguous window order, cannot focus")?
                    .1,
            )
        } else {
            None
        };
        self.bind(pid).await?;
        if let Some(id) = window {
            self.driver.focus_window(id).await?;
        }
        Ok(format!(
            "Selected {name} (pid {pid}). Observe it with computer({{}})."
        ))
    }

    async fn launch(&mut self, name: Option<&str>, urls: &[String], focus: bool) -> Result<String> {
        let mut args = json!({});
        if let Some(name) = name {
            ensure!(!name.trim().is_empty(), "empty app name");
            args["name"] = json!(name);
        }
        if !urls.is_empty() {
            args["urls"] = json!(urls);
        }
        let reply = invoke(&self.driver, "launch_app", args).await?;
        let receipt: String = reply.text.chars().take(300).collect();
        ensure!(!reply.is_error, "launch failed: {receipt}");
        let data = structured(&reply).unwrap_or_default();
        let exited = data
            .as_object()
            .is_some_and(|data| launched_process_running(data) == Some(false));
        let pid = data["pid"]
            .as_u64()
            .filter(|_| !exited)
            .and_then(|pid| u32::try_from(pid).ok());
        let Some(pid) = pid else {
            return Ok(format!(
                "{receipt} No process to select yet. Call apps to list apps."
            ));
        };
        // A new app can map its first window after launch_app returns.
        for delay in [0, 250, 500, 1000, 2000] {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            if usable(&self.driver.windows_of(pid).await?)?.contains_key(&pid) {
                break;
            }
        }
        self.select(pid, focus).await
    }

    /// The reply's text and, for a listing, the same facts as data.
    pub async fn apps(
        &mut self,
        request: Request,
        desktop: &Desktop,
    ) -> Result<(String, Option<Value>)> {
        let Request {
            select,
            display,
            launch,
            urls,
            focus,
        } = request;
        ensure!(
            display.is_none() || select == Some(Select::Desktop(Whole::Desktop)),
            "display requires select:\"desktop\""
        );
        // Refuse before launching an app or changing the selection.
        if focus {
            self.driver
                .check_focus(desktop)
                .map_err(anyhow::Error::msg)?;
        }
        let launches = launch.is_some() || !urls.is_empty();
        let message = match select {
            Some(_) if launches => anyhow::bail!("use either select or launch"),
            Some(Select::App(pid)) => self.select(pid, focus).await?,
            Some(Select::Desktop(_)) => {
                ensure!(!focus, "focus requires an app");
                self.select_desktop(display).await?
            }
            None if launches => {
                ensure!(
                    desktop.lists("launch_app"),
                    "Launching is disabled by the host"
                );
                self.launch(launch.as_deref(), &urls, focus).await?
            }
            None if focus => anyhow::bail!("focus requires select or launch"),
            None => {
                let (message, data) = self.list(desktop).await?;
                return Ok((message, Some(data)));
            }
        };
        Ok((message, None))
    }
}

// The packed surface keeps only the names needed for launch. Full identities
// and provenance are available through list_apps.
fn append_defaults(message: &mut String, defaults: &Value) {
    let Some(apps) = defaults.as_object() else {
        return;
    };
    let names: serde_json::Map<_, _> = apps
        .iter()
        .filter_map(|(kind, app)| Some((kind.clone(), json!(app["name"].as_str()?))))
        .collect();
    if !names.is_empty() {
        message.push_str(&format!("\ndefault_apps: {}", Value::Object(names)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_defaults_are_optional_and_contain_only_launch_names() {
        let mut message = String::from("Windows");
        for empty in [Value::Null, json!({})] {
            append_defaults(&mut message, &empty);
            assert_eq!(message, "Windows");
        }
        append_defaults(
            &mut message,
            &json!({
                "terminal":{"name":"Ghostty","identifier":"com.mitchellh.ghostty","source":"installed"}
            }),
        );
        assert_eq!(message, "Windows\ndefault_apps: {\"terminal\":\"Ghostty\"}");
    }

    #[test]
    fn only_visible_ordinary_windows_of_other_processes_are_listed() {
        let me = std::process::id();
        let data = json!({"windows":[
            {"pid":7,"window_id":1,"app_name":"Notes","title":"Back","is_on_screen":true,"z_index":1},
            {"pid":7,"window_id":2,"app_name":"Notes","title":"Front","is_on_screen":true,"z_index":5},
            {"pid":7,"window_id":8,"title":"","is_on_screen":true,"z_index":6,"kind":"passive_popup"},
            {"pid":8,"window_id":3,"app_name":"Hidden","title":"","is_on_screen":false,"z_index":9},
            {"pid":9,"window_id":4,"app_name":"Shared","title":"","is_on_screen":true,"z_index":9,
             "kind":"window_sharing_indicator"},
            {"pid":me,"window_id":5,"app_name":"cua-driver","title":"","is_on_screen":true,"z_index":9},
            {"pid":null,"window_id":6,"app_name":"","title":"","is_on_screen":true,"z_index":9},
            {"pid":10,"window_id":0,"app_name":"Ghost","title":"","is_on_screen":true,"z_index":9}
        ]});
        let apps = visible(&data).unwrap();
        assert_eq!(apps.keys().copied().collect::<Vec<_>>(), [7]);
        assert_eq!(apps[&7].windows.len(), 2);
        assert_eq!(apps[&7].front, (5, "Front".to_owned()));
        assert_eq!(apps[&7].front_window().unwrap().1, 2);
    }

    /// #10314: `computer` refused an app that `apps` had just selected.
    #[test]
    fn an_app_open_only_on_another_space_can_be_selected_and_observed() {
        let mut data = json!({"windows":[
            {"pid":7,"window_id":1,"app_name":"Hermes","title":"Chat","is_on_screen":false,
             "z_index":null,"on_current_space":false,"space_ids":[4]},
            {"pid":8,"window_id":2,"app_name":"Minimized","is_on_screen":false,
             "on_current_space":true,"space_ids":[1]},
            {"pid":9,"window_id":3,"app_name":"Ordered out","is_on_screen":false,
             "on_current_space":false,"space_ids":[]}
        ]});
        let apps = visible(&data).unwrap();
        assert_eq!(apps.keys().copied().collect::<Vec<_>>(), [7]);
        assert!(apps[&7].other_space);
        assert_eq!(apps[&7].front_window().unwrap().1, 1);
        let (windows, _) = super::super::authorized_windows(&data, 7).unwrap();
        assert_eq!(windows.keys().copied().collect::<Vec<_>>(), [1]);
        // A window on screen is the one to use, whatever is elsewhere.
        data["windows"].as_array_mut().unwrap().push(json!(
            {"pid":7,"window_id":5,"title":"Settings","is_on_screen":true,"z_index":0,
             "on_current_space":true,"space_ids":[1]}
        ));
        let apps = visible(&data).unwrap();
        assert!(!apps[&7].other_space);
        assert_eq!(apps[&7].front_window().unwrap().1, 5);
        let (windows, front) = super::super::authorized_windows(&data, 7).unwrap();
        assert_eq!(windows.keys().copied().collect::<Vec<_>>(), [5]);
        assert_eq!(front, Some(5));
    }

    #[test]
    fn incomplete_or_tied_stacks_do_not_pick_a_focus_target() {
        let mut data = json!({"windows":[{"pid":7,"window_id":11}]});
        assert_eq!(visible(&data).unwrap()[&7].front_window().unwrap().1, 11);
        data["windows"]
            .as_array_mut()
            .unwrap()
            .push(json!({"pid":7,"window_id":12,"z_index":5}));
        assert!(visible(&data).unwrap()[&7].front_window().is_none());
        data["windows"][0]["z_index"] = json!(5);
        assert!(visible(&data).unwrap()[&7].front_window().is_none());
    }

    #[test]
    fn requests_name_exactly_one_operation() {
        let parse = |args: Value| serde_json::from_value::<Request>(args);
        assert!(parse(json!({})).is_ok());
        assert!(parse(json!({"select":7})).is_ok());
        assert!(parse(json!({"select":7, "focus":true})).unwrap().focus);
        assert!(tool(false, true)["inputSchema"]["properties"]["focus"].is_object());
        assert!(parse(json!({"launch":"Notes"})).is_ok());
        let opened = parse(json!({"launch":"Notes","urls":["https://a.test/"]})).unwrap();
        assert_eq!(opened.urls, ["https://a.test/"]);
        let whole = parse(json!({"select":"desktop","display":"left"})).unwrap();
        assert_eq!(whole.select, Some(Select::Desktop(Whole::Desktop)));
        assert_eq!(whole.display.as_deref(), Some("left"));
        for bad in [
            json!({"pid":7}),
            json!({"select":"7"}),
            json!({"select":-1}),
            json!({"select":7,"foreground":true}),
            json!({"select":"Notes"}),
            json!({"select":{"pid":7}}),
        ] {
            assert!(parse(bad.clone()).is_err(), "{bad}");
        }
        assert_eq!(
            tool(false, false)["inputSchema"]["properties"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["display", "focus", "select"]
        );
        assert!(tool(true, false)["inputSchema"]["properties"]["launch"].is_object());
    }
}
